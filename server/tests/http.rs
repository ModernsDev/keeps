use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use keeps_server::{
    api::{AppState, router},
    jobs::Jobs,
    previews::PreviewStorage,
    store::Store,
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};
use tower::ServiceExt;

const SIGNING_KEY: &str = "test-preview-key-01234567890123456789";
fn state(root: &Path) -> Arc<AppState> {
    let originals = root.join("originals");
    std::fs::create_dir_all(&originals).unwrap();
    let keeps = root.join("keeps");
    let previews =
        PreviewStorage::new(&keeps, Some(&originals), "http://localhost", SIGNING_KEY).unwrap();
    let store = Arc::new(Store::open(&keeps.join("db/control_plane.sqlite"), true).unwrap());
    let jobs = Arc::new(
        Jobs::open_managed(&keeps.join("db/jobs.sqlite"), &originals, store.clone()).unwrap(),
    );
    Arc::new(AppState {
        store,
        previews: Arc::new(previews),
        jobs,
        access_token: SIGNING_KEY.into(),
        library_id: "photos".into(),
        original_root_names: Default::default(),
    })
}
async fn call(app: axum::Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {SIGNING_KEY}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
fn seed(state: &AppState, root: &Path, name: &str) -> String {
    let path = root.join("originals").join(name);
    std::fs::write(&path, b"original bytes").unwrap();
    let snapshot = json!({"captureTime":"2024-01-01T00:00:00.000Z","cameraMake":"Canon","cameraModel":"R3","lensModel":"50mm",
        "originalFilename":name,"contentFingerprint":name,"metadataFingerprint":format!("metadata-{name}"),"rating":1,"flagState":"unflagged","tags":[],
        "createdAt":"2024-01-01T00:00:00.000Z","updatedAt":"2024-01-01T00:00:00.000Z"});
    state
        .store
        .ingest_original(
            "photos",
            path.to_str().unwrap(),
            &json!({"contentHash":name,"sizeBytes":14,"role":"jpeg_original"}),
            &snapshot,
        )
        .unwrap()
}

#[tokio::test]
async fn trash_pages_follow_deletion_time_and_keep_same_second_photos() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let a = seed(&state, dir.path(), "a.jpg");
    let b = seed(&state, dir.path(), "b.jpg");
    let old = seed(&state, dir.path(), "old.jpg");
    let catalog =
        rusqlite::Connection::open(dir.path().join("keeps/db/control_plane.sqlite")).unwrap();
    for (id, time) in [(&a, 2_000_000), (&b, 2_000_000), (&old, 1_000_000)] {
        state.store.set_trashed("photos", id, true).unwrap();
        catalog.execute(
            "UPDATE catalog_trash_entries SET trashed_at=? WHERE library_id='photos' AND asset_id=?",
            rusqlite::params![time, id],
        ).unwrap();
    }
    let app = router(state);
    let query = "/libraries/photos/assets?trashed=true&sort=trash_desc&limit=1";
    let mut cursor = String::new();
    let mut ordered = vec![a, b];
    ordered.sort();
    ordered.push(old);
    for (id, time) in ordered.iter().zip([2_000_000, 2_000_000, 1_000_000]) {
        let (status, page) =
            call(app.clone(), "GET", &format!("{query}{cursor}"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["items"][0]["id"], *id);
        assert_eq!(page["items"][0]["trashedAt"], time);
        cursor = page["nextCursor"]
            .as_str()
            .map(|value| format!("&cursor={value}"))
            .unwrap_or_default();
    }
    assert!(cursor.is_empty());
}

#[tokio::test]
async fn nas_catalog_commands_queries_authentication_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let id = seed(&state, dir.path(), "photo.jpg");
    seed(&state, dir.path(), "second.jpg");
    let app = router(state.clone());
    let unauthenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/libraries/photos/assets")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        call(app.clone(), "GET", "/healthz", Value::Null).await.0,
        StatusCode::OK
    );
    let (status, page) = call(
        app.clone(),
        "GET",
        "/libraries/photos/assets?limit=1",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 2);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        page["items"][0]["paths"],
        json!([dir
            .path()
            .join("originals")
            .join(page["items"][0]["originalFilename"].as_str().unwrap())])
    );
    let cursor = page["nextCursor"].as_str().unwrap();
    assert!(cursor.starts_with("cd1."));
    let (status, next) = call(
        app.clone(),
        "GET",
        &format!("/libraries/photos/assets?limit=1&cursor={cursor}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(next["items"].as_array().unwrap().len(), 1);
    assert_ne!(next["items"][0]["id"], page["items"][0]["id"]);
    assert!(next["nextCursor"].is_null());
    let path = format!("/libraries/photos/assets/{}", id.to_uppercase());
    let patch =
        json!({"rating":5,"flagState":"picked","colorLabel":"green","tags":["旅行","family"]});
    let (status, updated) = call(app.clone(), "PATCH", &path, patch.clone()).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["rating"], 5);
    assert_eq!(updated["flagState"], "picked");
    let (_, filtered) = call(
        app.clone(),
        "GET",
        "/libraries/photos/assets?minRating=5&tag=family",
        Value::Null,
    )
    .await;
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["items"][0]["id"], id);
    let (_, counts) = call(app.clone(), "GET", "/libraries/photos/counts", Value::Null).await;
    assert_eq!(counts, json!({"all":2,"trashed":0,"picked":1}));
    assert_eq!(
        call(app.clone(), "PATCH", &path, json!({"rating":6}))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(
            app.clone(),
            "PATCH",
            &path,
            json!({"originalFilename":"moved.jpg"})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(app.clone(), "POST", &format!("{path}/trash"), Value::Null)
            .await
            .1["trashed"],
        true
    );
    assert_eq!(
        call(
            app.clone(),
            "GET",
            "/libraries/photos/assets?trashed=true",
            Value::Null
        )
        .await
        .1["total"],
        1
    );
    assert_eq!(
        call(app.clone(), "POST", &format!("{path}/restore"), Value::Null)
            .await
            .1["trashed"],
        false
    );
    assert_eq!(
        call(app.clone(), "PATCH", &path, json!({"colorLabel":null}))
            .await
            .1["colorLabel"],
        Value::Null
    );
    assert_eq!(
        call(
            app.clone(),
            "GET",
            "/libraries/photos/assets?cursor=bad",
            Value::Null
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        std::fs::read(dir.path().join("originals/photo.jpg")).unwrap(),
        b"original bytes"
    );
    drop(app);
    drop(state);
    let reopened = router(self::state(dir.path()));
    let (status, asset) = call(reopened, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(asset["rating"], 5);
    assert_eq!(asset["tags"], json!(["family", "旅行"]));
}

#[tokio::test]
async fn client_cannot_upload_ledger_originals_or_unsigned_derivatives() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state(dir.path()));
    for path in [
        "/libraries/photos/ops",
        "/devices/mac/heartbeat",
        "/derivatives/uploads",
        "/archive/receipts",
    ] {
        let status = call(app.clone(), "POST", path, json!({})).await.0;
        assert!(
            matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{path}: {status}"
        );
    }
    assert_eq!(
        call(app, "PUT", "/derivatives/local-upload/anything", json!({}))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn folders_jobs_are_library_scoped_and_removal_keeps_originals() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    seed(&state, dir.path(), "photo.jpg");
    let app = router(state.clone());
    let (status, folder) = call(
        app.clone(),
        "POST",
        "/libraries/photos/folders",
        json!({"path":"."}),
    )
    .await;
    assert!(status.is_success(), "{folder}");
    assert_eq!(folder["libraryID"], "photos");
    assert!(
        state.jobs.jobs(100).unwrap().is_empty(),
        "adding a folder must not scan"
    );
    let id = folder["id"].as_str().unwrap();
    let (_, folders) = call(app.clone(), "GET", "/libraries/photos/folders", Value::Null).await;
    assert_eq!(folders["folders"][0]["id"], id);
    assert!(folders["rootPath"].as_str().unwrap().ends_with("originals"));
    let (status, _) = call(
        app.clone(),
        "POST",
        &format!("/libraries/photos/folders/{id}/scan"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/photos/directories/refresh",
            json!({"path":state.jobs.root()}),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (_, jobs) = call(app.clone(), "GET", "/libraries/photos/jobs", Value::Null).await;
    assert_eq!(jobs["jobs"], json!([]));
    assert_eq!(
        call(app.clone(), "GET", "/libraries/other/jobs", Value::Null)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            app.clone(),
            "DELETE",
            &format!("/libraries/other/folders/{id}"),
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (status, _) = call(
        app.clone(),
        "DELETE",
        &format!("/libraries/photos/folders/{id}"),
        Value::Null,
    )
    .await;
    assert!(status.is_success());
    assert_eq!(
        std::fs::read(dir.path().join("originals/photo.jpg")).unwrap(),
        b"original bytes"
    );
}

#[tokio::test]
async fn nas_generated_preview_is_downloaded_by_signed_url() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let id = seed(&state, dir.path(), "photo.jpg");
    let generated = dir.path().join("generated.heic");
    std::fs::write(&generated, b"abc").unwrap();
    let object = state
        .previews
        .put_generated("photos", &id, "preview-hash", &generated)
        .unwrap();
    state.store.declare_generated_preview("photos",&id,&json!({"assetID":id,"role":"preview","fileObject":{"contentHash":"preview-hash","sizeBytes":3,"role":"preview"},"objectRef":object,"pixelSize":{"width":1200,"height":800}})).unwrap();
    let app = router(state);
    let (status, asset) = call(
        app.clone(),
        "GET",
        &format!("/libraries/photos/assets/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asset}");
    assert_eq!(asset["preview"]["width"], 1200);
    assert_eq!(asset["preview"]["version"], "preview-hash");
    let (status, metadata) = call(
        app.clone(),
        "GET",
        &format!(
            "/derivatives/{}?role=preview&libraryID=photos",
            id.to_uppercase()
        ),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{metadata}");
    assert_eq!(metadata["width"], asset["preview"]["width"]);
    assert_eq!(metadata["height"], asset["preview"]["height"]);
    assert_eq!(metadata["version"], asset["preview"]["version"]);
    let path = metadata["downloadURL"]
        .as_str()
        .unwrap()
        .strip_prefix("http://localhost")
        .unwrap();
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "abc"
    );
    let bad = format!("{path}tampered");
    assert_eq!(
        call(app, "GET", &bad, Value::Null).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn navigation_lists_empty_and_intermediate_directories_without_indexed_assets() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let root = state.jobs.root();
    for name in ["empty", "middle/leaf", ".hidden", "@eaDir", "#recycle"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("middle"), root.join("linked")).unwrap();
    for name in ["empty", "middle/leaf"] {
        state
            .store
            .initialize_original_root("photos", &root.join(name))
            .unwrap();
    }
    state
        .jobs
        .add_folder("photos", root.to_str().unwrap())
        .unwrap();
    let app = router(state.clone());
    let (status, page) = call(
        app.clone(),
        "GET",
        "/libraries/photos/navigation",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.get("location").is_none());
    assert!(page.get("local").is_none());
    assert!(page["path"].is_null());
    assert_eq!(page["directories"].as_array().unwrap().len(), 2);
    assert_eq!(page["directories"][0]["name"], "empty");
    assert_eq!(page["directories"][0]["hasChildren"], false);
    assert_eq!(page["directories"][1]["name"], "middle");
    assert_eq!(page["directories"][1]["hasChildren"], true);
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", root.join("middle").to_str().unwrap())
        .finish();
    let (status, page) = call(
        app,
        "GET",
        &format!("/libraries/photos/navigation?{query}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["directories"][0]["name"], "leaf");
}

#[tokio::test]
async fn navigation_enforces_active_library_roots_and_rejects_escape_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let root = state.jobs.root();
    for name in ["a/nested", "b", "inactive"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    for name in ["a/nested", "inactive"] {
        state
            .store
            .initialize_original_root("photos", &root.join(name))
            .unwrap();
    }
    state
        .jobs
        .add_folder("photos", root.join("a").to_str().unwrap())
        .unwrap();
    state
        .jobs
        .add_folder("photos", root.join("a/nested").to_str().unwrap())
        .unwrap();
    state
        .store
        .initialize_original_root("other", &root.join("b"))
        .unwrap();
    state
        .jobs
        .add_folder("other", root.join("b").to_str().unwrap())
        .unwrap();
    let inactive = state
        .jobs
        .add_folder("photos", root.join("inactive").to_str().unwrap())
        .unwrap();
    state.jobs.remove_folder(&inactive.id).unwrap();
    let app = router(state.clone());
    let (_, page) = call(
        app.clone(),
        "GET",
        "/libraries/photos/navigation",
        Value::Null,
    )
    .await;
    assert_eq!(page["directories"].as_array().unwrap().len(), 1);
    assert_eq!(page["directories"][0]["name"], "a");
    let (status, page) = call(
        app.clone(),
        "GET",
        "/libraries/unknown/navigation",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(page["detail"]["code"], "library_not_found");
    let mut denied = vec![
        (root.to_path_buf(), StatusCode::NOT_FOUND),
        (root.join("b"), StatusCode::NOT_FOUND),
        (root.join("inactive"), StatusCode::NOT_FOUND),
        (root.join("a/../b"), StatusCode::UNPROCESSABLE_ENTITY),
        (dir.path().to_path_buf(), StatusCode::UNPROCESSABLE_ENTITY),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("b"), root.join("a/link")).unwrap();
        denied.push((root.join("a/link"), StatusCode::NOT_FOUND));
    }
    for (path, expected) in denied {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("path", path.to_str().unwrap())
            .finish();
        let (status, body) = call(
            app.clone(),
            "GET",
            &format!("/libraries/photos/navigation?{query}"),
            Value::Null,
        )
        .await;
        assert_eq!(status, expected, "{}: {body}", path.display());
    }
}

#[tokio::test]
async fn navigation_photo_counts_are_distinct_recursive_live_catalog_counts() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let root = state.jobs.root();
    for name in ["foo/年份", "Foo", "foobar", "empty", "旅行_%"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    for name in ["foo/年份", "Foo", "foobar", "empty", "旅行_%"] {
        state
            .store
            .initialize_original_root("photos", &root.join(name))
            .unwrap();
    }
    state
        .jobs
        .add_folder("photos", root.to_str().unwrap())
        .unwrap();
    let first = seed(&state, dir.path(), "first.jpg");
    let second = seed(&state, dir.path(), "second.jpg");
    let trashed = seed(&state, dir.path(), "trashed.jpg");
    state.store.set_trashed("photos", &trashed, true).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("keeps/db/control_plane.sqlite")).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    db.execute_batch("DELETE FROM catalog_physical_files; DELETE FROM catalog_asset_directories;")
        .unwrap();
    for (relative, asset) in [
        ("foo/first.jpg", &first),
        ("foo/first.3FR", &first),
        ("foo/年份/second.jpg", &second),
        ("foo/trashed.jpg", &trashed),
    ] {
        db.execute("INSERT INTO catalog_physical_files(library_id,path,asset_id,content_hash,role) VALUES('photos',?1,?2,'fixture','jpeg_original')", rusqlite::params![root.join(relative).to_str().unwrap(), asset]).unwrap();
    }
    let app = router(state.clone());
    let (status, page) = call(
        app.clone(),
        "GET",
        "/libraries/photos/navigation",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    for directory in page["directories"].as_array().unwrap() {
        let expected = match directory["name"].as_str().unwrap() {
            "foo" => 2,
            "Foo" | "foobar" | "旅行_%" | "empty" => 0,
            name => panic!("unexpected {name}"),
        };
        assert_eq!(directory["photoCount"], expected, "{directory}");
        let expected_direct = if directory["name"] == "foo" {
            1
        } else {
            expected
        };
        assert_eq!(
            directory["directPhotoCount"], expected_direct,
            "{directory}"
        );
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("directory", directory["path"].as_str().unwrap())
            .finish();
        let (status, gallery) = call(
            app.clone(),
            "GET",
            &format!("/libraries/photos/assets?{query}"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{gallery}");
        assert_eq!(directory["photoCount"], gallery["total"]);
    }
    let direct_query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("directory", root.join("foo").to_str().unwrap())
        .append_pair("recursive", "false")
        .finish();
    let (status, direct) = call(
        app,
        "GET",
        &format!("/libraries/photos/assets?{direct_query}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(direct["total"], 1);
    let other = state
        .store
        .directory_photo_counts("other", &[root.join("foo").to_string_lossy().into_owned()])
        .unwrap();
    assert_eq!(other, vec![(0, 0)]);
}

#[tokio::test]
async fn hidden_directories_filter_before_paging_and_persist() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    for folder in ["private/nested", "private-other", "public"] {
        std::fs::create_dir_all(dir.path().join("originals").join(folder)).unwrap();
    }
    let root = dir.path().join("originals");
    let hidden = root.join("private").to_str().unwrap().to_string();
    let nested = format!("{hidden}/nested");
    let id = seed(&state, dir.path(), "private/a.jpg");
    seed(&state, dir.path(), "private/nested/b.jpg");
    seed(&state, dir.path(), "private-other/c.jpg");
    seed(&state, dir.path(), "public/d.jpg");
    state
        .store
        .patch_asset("photos", &id, &json!({"flagState":"picked"}))
        .unwrap();
    let app = router(state.clone());
    let endpoint = "/libraries/photos/hidden-directories";
    for path in [&hidden, &nested] {
        let (status, response) = call(
            app.clone(),
            "PUT",
            endpoint,
            json!({"path":path,"hidden":true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(response["paths"].as_array().unwrap().contains(&json!(path)));
    }
    let (_, page) = call(
        app.clone(),
        "GET",
        "/libraries/photos/assets?limit=1",
        Value::Null,
    )
    .await;
    assert_eq!(page["total"], 2);
    let cursor = page["nextCursor"].as_str().unwrap();
    assert!(cursor.starts_with("cd1."));
    let (status, next) = call(
        app.clone(),
        "GET",
        &format!("/libraries/photos/assets?limit=1&cursor={cursor}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(next["items"].as_array().unwrap().len(), 1);
    assert_ne!(next["items"][0]["id"], page["items"][0]["id"]);
    assert!(next["nextCursor"].is_null());
    let (_, counts) = call(app.clone(), "GET", "/libraries/photos/counts", Value::Null).await;
    assert_eq!(counts, json!({"all":2,"picked":0,"trashed":0}));
    let (_, counts) = call(
        app.clone(),
        "GET",
        "/libraries/photos/counts?showHidden=true",
        Value::Null,
    )
    .await;
    assert_eq!(counts["all"], 4);
    let (_, all) = call(
        app.clone(),
        "GET",
        "/libraries/photos/assets?showHidden=true",
        Value::Null,
    )
    .await;
    assert_eq!(all["total"], 4);
    let query = |path: &str| {
        format!(
            "/libraries/photos/assets?directory={}",
            url::form_urlencoded::byte_serialize(path.as_bytes()).collect::<String>()
        )
    };
    for path in [&hidden, &nested] {
        let (_, page) = call(app.clone(), "GET", &query(path), Value::Null).await;
        assert_eq!(page["total"], 1);
    }
    let (_, page) = call(
        app.clone(),
        "GET",
        "/libraries/photos/assets?q=a.jpg",
        Value::Null,
    )
    .await;
    assert_eq!(page["total"], 0);
    state.store.set_trashed("photos", &id, true).unwrap();
    let (_, page) = call(
        app.clone(),
        "GET",
        "/libraries/photos/assets?trashed=true",
        Value::Null,
    )
    .await;
    assert_eq!(page["total"], 0);
    assert_eq!(
        call(
            app.clone(),
            "PUT",
            endpoint,
            json!({"path":"relative","hidden":true})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (_, response) = call(
        app.clone(),
        "PUT",
        endpoint,
        json!({"path":hidden,"hidden":false}),
    )
    .await;
    assert_eq!(response, json!({"paths":[nested]}));
    drop(app);
    drop(state);
    let store = Store::open(&dir.path().join("keeps/db/control_plane.sqlite"), false).unwrap();
    assert_eq!(
        store.hidden_directories("photos").unwrap(),
        json!({"paths":[nested]})
    );
    assert_eq!(
        store.hidden_directories("another").unwrap(),
        json!({"paths":[]})
    );
}

#[tokio::test]
async fn version_api_requires_asset_membership_and_exposes_revision() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let state = state(&canonical);
    let id = seed(&state, &canonical, "one.jpg");
    let other = seed(&state, &canonical, "two.jpg");
    let folder = state.jobs.add_folder("photos", ".").unwrap();
    let app = router(state.clone());
    let route = format!("/libraries/photos/assets/{id}");
    let before = call(
        app.clone(),
        "GET",
        "/libraries/photos/revision",
        Value::Null,
    )
    .await
    .1["revision"]
        .as_i64()
        .unwrap();
    let (status, versions) = call(
        app.clone(),
        "GET",
        &format!("{route}/versions"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(versions["items"][0]["contentHash"], "one.jpg");
    assert_eq!(versions["items"][0]["isDefault"], true);
    assert_eq!(
        call(
            app.clone(),
            "PUT",
            &format!("{route}/default-version"),
            json!({"contentHash":"two.jpg"})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (status, versions) = call(
        app.clone(),
        "PUT",
        &format!("{route}/default-version"),
        json!({"contentHash":"one.jpg"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(versions["items"][0]["userSelected"], true);
    assert!(
        call(
            app.clone(),
            "GET",
            "/libraries/photos/revision",
            Value::Null
        )
        .await
        .1["revision"]
            .as_i64()
            .unwrap()
            > before
    );
    state.jobs.remove_folder(&folder.id).unwrap();
    let revision_before = state.store.library_revision("photos").unwrap();
    assert_eq!(
        call(
            app.clone(),
            "PUT",
            &format!("{route}/default-version"),
            json!({"contentHash":"one.jpg"})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        state.store.library_revision("photos").unwrap(),
        revision_before
    );
    let candidates = call(
        app,
        "GET",
        &format!("{route}/version-candidates"),
        Value::Null,
    )
    .await
    .1;
    assert_eq!(candidates["items"][0]["assetID"], other);
    assert_eq!(
        std::fs::read(dir.path().join("originals/one.jpg")).unwrap(),
        b"original bytes"
    );
}

#[tokio::test]
async fn rejects_unknown_library_but_accepts_configured_empty_library() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let app = router(state.clone());
    for endpoint in [
        "counts",
        "assets",
        "revision",
        "directories",
        "navigation",
        "folders",
        "jobs",
        "hidden-directories",
    ] {
        let (status, body) = call(
            app.clone(),
            "GET",
            &format!("/libraries/hechuan/{endpoint}"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{endpoint}: {body}");
        assert_eq!(body["detail"]["code"], "library_not_found");
        let (status, body) = call(
            app.clone(),
            "GET",
            &format!("/libraries/photos/{endpoint}"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{endpoint}: {body}");
    }
    let (status, body) = call(
        app.clone(),
        "POST",
        "/libraries/hechuan/folders",
        json!({"path":"."}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(state.jobs.folders().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_library_preview_metadata_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state(dir.path()));
    let (status, body) = call(
        app,
        "GET",
        "/derivatives/00000000-0000-0000-0000-000000000001?role=preview&libraryID=hechuan",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "library_not_found");
}

#[tokio::test]
async fn catalog_revision_api_tracks_changed_branches_and_preserves_default_contract() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let root = dir.path().join("originals");
    std::fs::create_dir_all(root.join("2026/summer")).unwrap();
    std::fs::create_dir_all(root.join("2025")).unwrap();
    let id = seed(&state, dir.path(), "2026/summer/one.jpg");
    seed(&state, dir.path(), "2025/two.jpg");
    let app = router(state.clone());
    let revision_route = |path: &Path, children: bool| {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("path", path.to_str().unwrap())
            .append_pair("includeChildren", if children { "true" } else { "false" })
            .finish();
        format!("/libraries/photos/revision?{query}")
    };
    let (status, before) = call(
        app.clone(),
        "GET",
        "/libraries/photos/revision",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before["isUpdating"], false);
    assert!(before["revision"].as_i64().unwrap() > 0);
    let sibling_route = revision_route(&root.join("2025"), false);
    let sibling_before = call(app.clone(), "GET", &sibling_route, Value::Null)
        .await
        .1;
    let (status, updated) = call(
        app.clone(),
        "PATCH",
        &format!("/libraries/photos/assets/{id}"),
        json!({"rating":5}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let after = call(
        app.clone(),
        "GET",
        "/libraries/photos/revision",
        Value::Null,
    )
    .await
    .1;
    assert!(after["revision"].as_i64().unwrap() > before["revision"].as_i64().unwrap());
    for path in [&root, &root.join("2026"), &root.join("2026/summer")] {
        let (status, branch) = call(
            app.clone(),
            "GET",
            &revision_route(path, false),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{branch}");
        assert_eq!(
            branch,
            json!({"path":path,"revision":after["revision"],"generation":after["generation"],"isUpdating":false})
        );
    }
    assert_eq!(
        call(app.clone(), "GET", &sibling_route, Value::Null)
            .await
            .1,
        sibling_before
    );
    let (status, tree) = call(
        app.clone(),
        "GET",
        &revision_route(&root, true),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{tree}");
    assert_eq!(
        tree["children"],
        json!([
            {"path":root.join("2025"),"revision":sibling_before["revision"],"isUpdating":false},
            {"path":root.join("2026"),"revision":after["revision"],"isUpdating":false},
        ])
    );
    let (status, root_tree) = call(
        app.clone(),
        "GET",
        "/libraries/photos/revision?includeChildren=true",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{root_tree}");
    assert_eq!(root_tree["revision"], after["revision"]);
    assert!(root_tree["children"].is_array());
    let directory_query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("directory", root.join("2026").to_str().unwrap())
        .finish();
    let (status, assets) = call(
        app.clone(),
        "GET",
        &format!("/libraries/photos/assets?{directory_query}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{assets}");
    assert_eq!(assets["revision"], after["revision"]);
    assert_eq!(assets["isUpdating"], false);
    assert_eq!(assets["items"][0]["rating"], 5);
    let (status, empty) = call(
        app.clone(),
        "GET",
        &revision_route(&root.join("not-on-disk"), false),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["revision"], 0);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/libraries/photos/revision?includeChildren=true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn catalog_revision_api_exposes_batch_activity_by_scope_until_completion() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let root = dir.path().join("originals");
    for name in ["first", "second"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
        seed(&state, dir.path(), &format!("{name}/photo.jpg"));
    }
    let app = router(state.clone());
    let route = |key: &str, path: &Path| {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(key, path.to_str().unwrap())
            .append_pair("includeChildren", "true")
            .finish();
        format!(
            "/libraries/photos/{}?{query}",
            if key == "path" { "revision" } else { "assets" }
        )
    };
    let first = root.join("first");
    let second = root.join("second");
    let before = call(app.clone(), "GET", &route("path", &root), Value::Null)
        .await
        .1;
    state
        .store
        .note_revision_activity("photos", "batch", first.to_str().unwrap())
        .unwrap();
    let active = call(app.clone(), "GET", &route("path", &root), Value::Null)
        .await
        .1;
    assert_eq!(active["isUpdating"], true);
    assert_eq!(active["revision"], before["revision"]);
    assert_eq!(active["children"][0]["path"], json!(first));
    assert_eq!(active["children"][0]["isUpdating"], true);
    assert_eq!(active["children"][1]["path"], json!(second));
    assert_eq!(active["children"][1]["isUpdating"], false);
    for (path, updating) in [(&first, true), (&second, false)] {
        let (status, page) = call(app.clone(), "GET", &route("directory", path), Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["isUpdating"], updating);
    }
    let library_active = call(
        app.clone(),
        "GET",
        "/libraries/photos/revision",
        Value::Null,
    )
    .await
    .1;
    assert_eq!(library_active["isUpdating"], true);
    state
        .store
        .note_revision_activity("photos", "batch", second.to_str().unwrap())
        .unwrap();
    let expanded = call(app.clone(), "GET", &route("path", &root), Value::Null)
        .await
        .1;
    assert_eq!(expanded["revision"], active["revision"]);
    assert_eq!(expanded["children"][0], active["children"][0]);
    assert_eq!(expanded["children"][1]["isUpdating"], true);
    assert_eq!(
        expanded["children"][1]["revision"],
        active["children"][1]["revision"]
    );
    assert_eq!(
        call(
            app.clone(),
            "GET",
            "/libraries/photos/revision",
            Value::Null
        )
        .await
        .1,
        library_active
    );
    state.store.finish_revision_batch("batch", false).unwrap();
    let stable = call(app.clone(), "GET", &route("path", &root), Value::Null)
        .await
        .1;
    assert_eq!(stable["isUpdating"], false);
    assert_eq!(stable["revision"], expanded["revision"]);
    for (index, path) in [&first, &second].iter().enumerate() {
        assert_eq!(stable["children"][index]["isUpdating"], false);
        assert_eq!(
            stable["children"][index]["revision"],
            expanded["children"][index]["revision"]
        );
        assert_eq!(
            call(app.clone(), "GET", &route("directory", path), Value::Null)
                .await
                .1["isUpdating"],
            false
        );
    }
    let library_stable = call(app, "GET", "/libraries/photos/revision", Value::Null)
        .await
        .1;
    assert_eq!(library_stable["isUpdating"], false);
    assert_eq!(library_stable["revision"], library_active["revision"]);
}

#[tokio::test]
async fn catalog_revision_api_rejects_invalid_paths() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state(dir.path()));
    for path in ["relative", "/photos/../other", "", "/photos\0bad"] {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("path", path)
            .finish();
        let (status, body) = call(
            app.clone(),
            "GET",
            &format!("/libraries/photos/revision?{query}"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path:?}: {body}");
    }
    let (status, body) = call(
        app,
        "GET",
        "/libraries/unknown/revision?includeChildren=true",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn cache_status_and_role_signed_streaming_preserve_original_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let id = seed(&state, dir.path(), "standard.jpg");
    state.store.reconcile_cache().unwrap();
    let source = dir.path().join("originals/standard.jpg");
    let generated = dir.path().join("thumb.heic");
    std::fs::write(&generated, b"small thumbnail").unwrap();
    let object = state
        .previews
        .put_generated("photos", &id, "thumbnail-hash", &generated)
        .unwrap();
    let db = rusqlite::Connection::open(dir.path().join("keeps/db/control_plane.sqlite")).unwrap();
    let thumb =
        json!({"objectRef":object,"width":512,"height":384,"version":"spec:thumbnail-hash"});
    let standard = json!({"path":source,"width":4000,"height":3000,"version":"standard.jpg","sizeBytes":14,"mtimeNs":keeps_server::cache_pipeline::file_mtime(&source).unwrap()});
    db.execute(
        "UPDATE media_cache SET status='ready',thumbnail=?,standard=?",
        rusqlite::params![thumb.to_string(), standard.to_string()],
    )
    .unwrap();
    let app = router(state.clone());
    let (status, asset) = call(
        app.clone(),
        "GET",
        &format!("/libraries/photos/assets/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(asset["thumbnail"]["width"], 512);
    assert_eq!(asset["standard"]["width"], 4000);
    let (status, descriptor) = call(
        app.clone(),
        "GET",
        &format!("/derivatives/{id}?role=standard&libraryID=photos"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let url = url::Url::parse(descriptor["downloadURL"].as_str().unwrap()).unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(url.path())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/jpeg");
    assert_eq!(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        b"original bytes"
    );
    let (status, progress) = call(
        app.clone(),
        "GET",
        "/libraries/photos/cache-status",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(progress["counts"]["ready"], 1);
    assert_eq!(
        call(
            app.clone(),
            "GET",
            "/libraries/other/cache-status",
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let mut bad = url.path().to_owned();
    bad.push('x');
    assert_ne!(
        app.oneshot(Request::builder().uri(bad).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(std::fs::read(source).unwrap(), b"original bytes");
}

#[tokio::test]
async fn video_cover_never_exposes_video_as_standard_photo() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let id = seed(&state, dir.path(), "movie.mov");
    state.store.reconcile_cache().unwrap();
    let path = dir.path().join("originals/movie.mov");
    let cover = dir.path().join("cover.heic");
    std::fs::write(&cover, b"cover").unwrap();
    let object = state
        .previews
        .put_generated_role("photos", &id, "cover", &cover, "thumbnail")
        .unwrap();
    let db = rusqlite::Connection::open(dir.path().join("keeps/db/control_plane.sqlite")).unwrap();
    db.execute(
        "UPDATE media_cache SET status='ready',thumbnail=?,standard=?",
        rusqlite::params![
            json!({"objectRef":object,"width":512,"height":288,"version":"cover"}).to_string(),
            json!({"path":path,"width":1920,"height":1080,"version":"movie.mov"}).to_string()
        ],
    )
    .unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM videos", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let app = router(state);
    let (status, asset) = call(
        app.clone(),
        "GET",
        &format!("/libraries/photos/assets/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(asset["standard"].is_null());
    assert!(!asset["thumbnail"].is_null());
    assert_eq!(
        call(
            app,
            "GET",
            &format!("/derivatives/{id}?role=standard"),
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn deferred_3fr_keeps_thumbnail_without_raw_standard_link() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let id = seed(&state, dir.path(), "capture.3fr");
    state.store.reconcile_cache().unwrap();
    let path = dir.path().join("originals/capture.3fr");
    let cover = dir.path().join("cover.heic");
    std::fs::write(&cover, b"cover").unwrap();
    let object = state
        .previews
        .put_generated_role("photos", &id, "cover", &cover, "thumbnail")
        .unwrap();
    let db = rusqlite::Connection::open(dir.path().join("keeps/db/control_plane.sqlite")).unwrap();
    db.execute(
        "UPDATE media_cache SET status='ready',thumbnail=?,standard=?",
        rusqlite::params![
            json!({"objectRef":object,"width":512,"height":288,"version":"cover"}).to_string(),
            json!({"path":path,"width":1920,"height":1080,"version":"capture.3fr","deferred":true})
                .to_string()
        ],
    )
    .unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM photos", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let app = router(state);
    let (status, asset) = call(
        app.clone(),
        "GET",
        &format!("/libraries/photos/assets/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(asset["standard"].is_null());
    assert!(!asset["thumbnail"].is_null());
    assert_eq!(
        call(
            app,
            "GET",
            &format!("/derivatives/{id}?role=standard"),
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn imports_flatten_grouped_files_verify_and_publish_only_on_finish() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state.jobs.add_folder("photos", ".").unwrap();
    let root = state.jobs.root().to_path_buf();
    let existing = root.join("IMG.CR3");
    std::fs::write(&existing, b"existing").unwrap();
    let digest = keeps_server::media::hex(Sha256::digest(b"existing"));
    state.store.ingest_original(
        "photos",
        existing.to_str().unwrap(),
        &json!({"contentHash":digest,"sizeBytes":8,"role":"raw_original"}),
        &json!({"originalFilename":"IMG.CR3","contentFingerprint":digest,"metadataFingerprint":"fixture","createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z","rating":0,"flagState":"unflagged","tags":[]}),
    ).unwrap();
    let app = router(state.clone());
    let batch = uuid::Uuid::new_v4().to_string().to_uppercase();
    let paths = [
        "card1/IMG.CR3",
        "card1/IMG.CR3.xmp",
        "card1/IMG.heic",
        "card2/IMG.CR3",
        "card2/IMG.xmp",
        "card3/nested/IMG.JPG",
        "card3/nested/IMG.JPG.xmp",
        "card4/nested/IMG.JpEg",
    ];
    let bytes = |path: &str| -> &[u8] {
        if path.ends_with(".xmp") {
            br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about=""/></rdf:RDF></x:xmpmeta>"#
        } else {
            b"imported original"
        }
    };
    let files: Vec<_> = paths.iter().map(|p| {
        let data = bytes(p);
        json!({"id":uuid::Uuid::new_v4().to_string().to_uppercase(),"relativePath":p,"size":data.len(),"sha256":keeps_server::media::hex(Sha256::digest(data))})
    }).collect();
    let manifest = json!({"id":batch,"targetPath":root,"files":files});
    let (status, prepared) = call(
        app.clone(),
        "POST",
        "/libraries/photos/imports",
        manifest.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let names = [
        "IMG (1).CR3",
        "IMG (1).CR3.xmp",
        "IMG (1).heic",
        "IMG (2).CR3",
        "IMG (2).xmp",
        "IMG (3).JPG",
        "IMG (3).JPG.xmp",
        "IMG (4).JpEg",
    ];
    let finish_url = format!("/libraries/photos/imports/{batch}/finish");
    assert_eq!(
        call(app.clone(), "POST", &finish_url, Value::Null).await.0,
        StatusCode::CONFLICT
    );
    for (index, file) in files.iter().enumerate() {
        let url = format!(
            "/libraries/photos/imports/{batch}/files/{}",
            file["id"].as_str().unwrap()
        );
        if index == 0 {
            for wrong in [
                b"short".as_slice(),
                b"corrupted content".as_slice(),
                b"longer than declared data".as_slice(),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("PUT")
                            .uri(&url)
                            .header("authorization", format!("Bearer {SIGNING_KEY}"))
                            .body(Body::from(wrong))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
                assert!(!root.join(names[index]).exists());
            }
        }
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(&url)
                        .header("authorization", format!("Bearer {SIGNING_KEY}"))
                        .body(Body::from(bytes(paths[index])))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert!(
            !root.join(names[index]).exists(),
            "original published before finish"
        );
    }
    let resumed = call(
        app.clone(),
        "POST",
        "/libraries/photos/imports",
        manifest.clone(),
    )
    .await
    .1;
    assert!(
        resumed["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["uploaded"] == true)
    );
    let completed = call(app.clone(), "POST", &finish_url, Value::Null).await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    let (_, published) = call(
        app.clone(),
        "POST",
        "/libraries/photos/imports",
        manifest.clone(),
    )
    .await;
    for (relative, name) in paths.iter().zip(names) {
        let item = published["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["relativePath"] == *relative)
            .unwrap();
        assert_eq!(item["fileName"], name);
    }
    let repeated = call(app.clone(), "POST", &finish_url, Value::Null).await;
    assert_eq!(completed.1["job"]["id"], repeated.1["job"]["id"]);
    for (relative, name) in paths.iter().zip(names) {
        assert_eq!(std::fs::read(root.join(name)).unwrap(), bytes(relative));
    }
    assert_eq!(std::fs::read(root.join("IMG.CR3")).unwrap(), b"existing");
    let mut changed = manifest.clone();
    changed["files"][0]["relativePath"] = json!("changed.CR3");
    assert_eq!(
        call(app.clone(), "POST", "/libraries/photos/imports", changed)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let reopened = Jobs::open_managed(
        &dir.path().join("keeps/db/jobs.sqlite"),
        &root,
        state.store.clone(),
    )
    .unwrap();
    assert!(
        reopened
            .job(completed.1["job"]["id"].as_str().unwrap())
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn imports_reject_escape_symlinks_untracked_targets_and_preserve_late_collision() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let root = state.jobs.root().to_path_buf();
    let app = router(state.clone());
    let batch = uuid::Uuid::new_v4().to_string();
    let file = uuid::Uuid::new_v4().to_string();
    let data = b"new raw";
    let manifest = json!({"id":batch,"targetPath":root,"files":[{"id":file,"relativePath":"sub/IMG.RAW","size":data.len(),"sha256":keeps_server::media::hex(Sha256::digest(data))}]});
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/photos/imports",
            manifest.clone()
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    state.jobs.add_folder("photos", ".").unwrap();
    for source in [
        "../IMG.RAW",
        "/IMG.RAW",
        "sub/../IMG.RAW",
        "IMG.PNG",
        ".RAW",
    ] {
        let mut bad = manifest.clone();
        bad["files"][0]["relativePath"] = json!(source);
        assert_eq!(
            call(app.clone(), "POST", "/libraries/photos/imports", bad)
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    std::os::unix::fs::symlink(dir.path(), root.join("escape")).unwrap();
    for destination in [root.join("escape"), dir.path().to_path_buf()] {
        let mut bad = manifest.clone();
        bad["targetPath"] = json!(destination);
        assert_eq!(
            call(app.clone(), "POST", "/libraries/photos/imports", bad)
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        call(app.clone(), "POST", "/libraries/photos/imports", manifest)
            .await
            .0,
        StatusCode::OK
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/libraries/photos/imports/{batch}/files/{file}"))
                .header("authorization", format!("Bearer {SIGNING_KEY}"))
                .body(Body::from(data.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    std::fs::write(root.join("IMG.RAW"), b"external original").unwrap();
    assert_eq!(
        call(
            app.clone(),
            "POST",
            &format!("/libraries/photos/imports/{batch}/finish"),
            Value::Null
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        std::fs::read(root.join("IMG.RAW")).unwrap(),
        b"external original"
    );
}

#[tokio::test]
async fn create_directory_selects_visible_child_and_preserves_existing_files() {
    let fixture = tempfile::tempdir().unwrap();
    let state = state(fixture.path());
    state.jobs.add_folder("photos", ".").unwrap();
    let parent = state.jobs.root().to_path_buf();
    let app = router(state);
    let request = json!({"parentPath":parent,"name":"旅行 2026"});
    let (status, created) = call(
        app.clone(),
        "POST",
        "/libraries/photos/directories",
        request.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["path"], parent.join("旅行 2026").to_str().unwrap());
    assert!(parent.join("旅行 2026").is_dir());
    let (_, navigation) = call(
        app.clone(),
        "GET",
        "/libraries/photos/navigation",
        Value::Null,
    )
    .await;
    assert!(
        navigation["directories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|directory| directory["path"] == created["path"])
    );
    std::fs::write(parent.join("旅行 2026/photo.raw"), b"keep original").unwrap();
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/photos/directories",
            request
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        std::fs::read(parent.join("旅行 2026/photo.raw")).unwrap(),
        b"keep original"
    );
    std::fs::write(parent.join("existing.raw"), b"original").unwrap();
    assert_eq!(
        call(
            app,
            "POST",
            "/libraries/photos/directories",
            json!({"parentPath":parent,"name":"existing.raw"})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        std::fs::read(parent.join("existing.raw")).unwrap(),
        b"original"
    );
}

#[tokio::test]
async fn create_directory_rejects_invalid_names_and_untracked_parents() {
    let fixture = tempfile::tempdir().unwrap();
    let state = state(fixture.path());
    let root = state.jobs.root().to_path_buf();
    std::fs::create_dir(root.join("tracked")).unwrap();
    std::fs::create_dir(root.join("other")).unwrap();
    state
        .store
        .initialize_original_root("photos", &root.join("tracked"))
        .unwrap();
    state
        .store
        .initialize_original_root("another-library", &root.join("other"))
        .unwrap();
    state.jobs.add_folder("photos", "tracked").unwrap();
    state.jobs.add_folder("another-library", "other").unwrap();
    let app = router(state);
    for name in [
        "",
        "  ",
        ".",
        "..",
        ".hidden",
        "@eaDir",
        "#recycle",
        "a/b",
        "a\\b",
        "/absolute",
        "nul\0",
        "tab\t",
        "line\n",
    ] {
        let (status, error) = call(
            app.clone(),
            "POST",
            "/libraries/photos/directories",
            json!({"parentPath":root.join("tracked"),"name":name}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{name:?}: {error}"
        );
    }
    for parent in [root.clone(), root.join("other")] {
        assert_eq!(
            call(
                app.clone(),
                "POST",
                "/libraries/photos/directories",
                json!({"parentPath":parent,"name":"new"})
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert!(!parent.join("new").exists());
    }
    for parent in [
        fixture.path().to_path_buf(),
        root.join("tracked/../other"),
        root.join("missing"),
    ] {
        assert_eq!(
            call(
                app.clone(),
                "POST",
                "/libraries/photos/directories",
                json!({"parentPath":parent,"name":"new"})
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(!parent.join("new").exists());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("other"), root.join("tracked/link")).unwrap();
        assert_eq!(
            call(
                app,
                "POST",
                "/libraries/photos/directories",
                json!({"parentPath":root.join("tracked/link"),"name":"new"})
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(!root.join("other/new").exists());
    }
}

#[tokio::test]
async fn imports_without_client_digest_validate_size_and_resume_staged_upload() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state.jobs.add_folder("photos", ".").unwrap();
    let root = state.jobs.root().to_path_buf();
    let app = router(state.clone());
    let batch = uuid::Uuid::new_v4().to_string();
    let file = uuid::Uuid::new_v4().to_string();
    let data = b"streamed original";
    let manifest = json!({"id":batch,"targetPath":root,"files":[{
        "id":file,"relativePath":"card/IMG.CR3","size":data.len()
    }]});
    let (status, prepared) = call(
        app.clone(),
        "POST",
        "/libraries/photos/imports",
        manifest.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    assert!(prepared["files"][0].get("sha256").is_none());
    let url = format!("/libraries/photos/imports/{batch}/files/{file}");
    for wrong in [
        b"short".as_slice(),
        b"larger than declared original".as_slice(),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&url)
                    .header("authorization", format!("Bearer {SIGNING_KEY}"))
                    .body(Body::from(wrong))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }
    // A process may stop after linking the upload but before recording completion.
    let staged = root.join(format!(".keeps-import-{batch}-{file}"));
    std::fs::write(&staged, b"different content").unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(&url)
                .header("authorization", format!("Bearer {SIGNING_KEY}"))
                .body(Body::from(data.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(std::fs::read(&staged).unwrap(), b"different content");
    std::fs::write(&staged, data).unwrap();
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&url)
                    .header("authorization", format!("Bearer {SIGNING_KEY}"))
                    .body(Body::from(data.as_slice()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let (status, resumed) = call(
        app.clone(),
        "POST",
        "/libraries/photos/imports",
        manifest.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["files"][0]["uploaded"], true);
    assert!(resumed["files"][0].get("sha256").is_none());
    assert_eq!(
        resumed["files"][0]["receivedSha256"],
        keeps_server::media::hex(Sha256::digest(data))
    );
    let completed = call(
        app.clone(),
        "POST",
        &format!("/libraries/photos/imports/{batch}/finish"),
        Value::Null,
    )
    .await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    assert_eq!(std::fs::read(root.join("IMG.CR3")).unwrap(), data);
    assert!(!staged.exists());
}

#[tokio::test]
async fn imports_cross_directory_skip_reports_existing_path_and_needs_no_index_job() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state.jobs.add_folder("photos", ".").unwrap();
    let root = state.jobs.root();
    std::fs::create_dir(root.join("existing")).unwrap();
    std::fs::create_dir(root.join("target")).unwrap();
    let original = root.join("existing/photo.jpg");
    std::fs::write(&original, b"original").unwrap();
    let hash = keeps_server::media::hex(Sha256::digest(b"original"));
    state.store.ingest_original("photos", original.to_str().unwrap(),
        &json!({"contentHash":hash,"sizeBytes":8,"role":"jpeg_original"}),
        &json!({"originalFilename":"photo.jpg","contentFingerprint":hash,"metadataFingerprint":"meta","rating":0,"flagState":"unflagged","tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"})
    ).unwrap();
    let app = router(state.clone());
    let batch = uuid::Uuid::new_v4();
    let file = uuid::Uuid::new_v4();
    let sidecar = uuid::Uuid::new_v4();
    let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about=""/></rdf:RDF></x:xmpmeta>"#;
    let target = root.join("target");
    let manifest = json!({"id":batch,"targetPath":target,"deduplicate":true,"files":[
        {"id":file,"relativePath":"photo.jpg","size":8},
        {"id":sidecar,"relativePath":"photo.jpg.xmp","size":xmp.len()}
    ]});
    let (status, body) = call(
        app.clone(),
        "POST",
        "/libraries/photos/imports",
        manifest.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let finish_url = format!("/libraries/photos/imports/{batch}/finish");
    for (id, bytes) in [(file, b"original".as_slice()), (sidecar, xmp.as_slice())] {
        upload_import_fixture(&app, batch, id, bytes).await;
        let stage = target.join(format!(".keeps-import-{batch}-{id}"));
        assert_eq!(std::fs::read(stage).unwrap(), bytes);
    }
    let (_, staged) = call(app.clone(), "GET", &finish_url, Value::Null).await;
    assert_eq!(staged["status"], "uploading");
    assert_eq!(staged["completedFiles"], 0);
    assert!(staged["job"].is_null());
    let (status, queued) = call(
        app.clone(),
        "POST",
        &format!("{finish_url}?async=true"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    assert_eq!(queued["status"], "publishing");
    for _ in 0..2 {
        let (status, body) = call(app.clone(), "POST", &finish_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "finished");
        let (_, resumed) = call(
            app.clone(),
            "POST",
            "/libraries/photos/imports",
            manifest.clone(),
        )
        .await;
        assert!(
            resumed["files"]
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["matched"] == true
                    && f["skipped"] == true
                    && f["uploaded"] == true
                    && f["duplicatePath"] == json!(original))
        );
    }
    let (status, body) = call(
        app,
        "GET",
        &format!("/libraries/photos/imports/{batch}/finish"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "finished", "{body}");
    assert_eq!(body["duplicatePaths"], json!([original]));
    assert_eq!(body["skippedFiles"], 2);
    assert!(body["job"].is_null());
    assert_eq!(std::fs::read_dir(root.join("target")).unwrap().count(), 0);
    assert_eq!(std::fs::read(original).unwrap(), b"original");
}

#[tokio::test]
async fn disabling_import_dedup_does_not_publish_a_known_photo_in_another_directory() {
    assert_cross_directory_identity_rejected(true).await;
}

#[tokio::test]
async fn imports_resolve_software_original_document_id_before_publication() {
    assert_cross_directory_identity_rejected(false).await;
}

async fn assert_cross_directory_identity_rejected(keeps_id: bool) {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state.jobs.add_folder("photos", ".").unwrap();
    let root = state.jobs.root();
    std::fs::create_dir(root.join("existing")).unwrap();
    std::fs::create_dir(root.join("target")).unwrap();
    let original = root.join("existing/photo.jpg");
    std::fs::write(&original, b"original").unwrap();
    let identity = uuid::Uuid::new_v4();
    let document_id = "xmp.did:original-document-preflight-regression";
    let mut snapshot = json!({"originalFilename":"photo.jpg","contentFingerprint":"known","metadataFingerprint":"meta","rating":0,"flagState":"unflagged","tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"});
    let identity_attribute = if keeps_id {
        snapshot["photoID"] = json!(identity);
        format!(
            r#"xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Identifier="https://keeps.photos/photo/{identity}""#
        )
    } else {
        snapshot["originalDocumentID"] = json!(document_id);
        format!(
            r#"xmlns:xmpMM="http://ns.adobe.com/xap/1.0/mm/" xmpMM:OriginalDocumentID="{document_id}""#
        )
    };
    state
        .store
        .ingest_original(
            "photos",
            original.to_str().unwrap(),
            &json!({"contentHash":"known","sizeBytes":8,"role":"jpeg_original"}),
            &snapshot,
        )
        .unwrap();
    let app = router(state.clone());
    let batch = stage_import_with_xmp(app.clone(), &root.join("target"), &identity_attribute).await;
    let (status, body) = call(
        app,
        "POST",
        &format!("/libraries/photos/imports/{batch}/finish"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("照片已归属其他目录"), "{body}");
    assert!(!root.join("target/photo.jpg").exists());
    assert!(!root.join("target/photo.jpg.xmp").exists());
    assert_eq!(std::fs::read(&original).unwrap(), b"original");
}

async fn stage_import_with_xmp(
    app: axum::Router,
    target: &Path,
    identity_attribute: &str,
) -> uuid::Uuid {
    let batch = uuid::Uuid::new_v4();
    let original_id = uuid::Uuid::new_v4();
    let sidecar_id = uuid::Uuid::new_v4();
    let sidecar = format!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" {identity_attribute} /></rdf:RDF></x:xmpmeta>"#
    );
    let files = [
        (original_id, "photo.jpg", b"different bytes".to_vec()),
        (sidecar_id, "photo.jpg.xmp", sidecar.into_bytes()),
    ];
    let manifest = files
        .iter()
        .map(|(id, name, bytes)| json!({"id":id,"relativePath":name,"size":bytes.len()}))
        .collect::<Vec<_>>();
    let (status, prepared) = call(
        app.clone(),
        "POST",
        "/libraries/photos/imports",
        json!({"id":batch,"targetPath":target,"deduplicate":false,"files":manifest}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    for (id, _, bytes) in files {
        upload_import_fixture(&app, batch, id, &bytes).await;
    }
    batch
}

async fn upload_import_fixture(
    app: &axum::Router,
    batch: uuid::Uuid,
    id: uuid::Uuid,
    bytes: &[u8],
) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/libraries/photos/imports/{batch}/files/{id}"))
                .header("authorization", format!("Bearer {SIGNING_KEY}"))
                .body(Body::from(bytes.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
}

#[tokio::test]
async fn imports_reserve_software_identity_until_first_batch_is_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state.jobs.add_folder("photos", ".").unwrap();
    let first = state.jobs.root().join("first");
    let second = state.jobs.root().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let app = router(state.clone());
    let identity = r#"xmlns:xmpMM="http://ns.adobe.com/xap/1.0/mm/" xmpMM:OriginalDocumentID="xmp.did:claim-regression""#;
    let first_batch = stage_import_with_xmp(app.clone(), &first, identity).await;
    let second_batch = stage_import_with_xmp(app.clone(), &second, identity).await;
    let (first_status, first_body) = call(
        app.clone(),
        "POST",
        &format!("/libraries/photos/imports/{first_batch}/finish"),
        Value::Null,
    )
    .await;
    assert_eq!(first_status, StatusCode::OK, "{first_body}");
    let (second_status, second_body) = call(
        app,
        "POST",
        &format!("/libraries/photos/imports/{second_batch}/finish"),
        Value::Null,
    )
    .await;
    assert_eq!(second_status, StatusCode::CONFLICT, "{second_body}");
    assert!(
        second_body.to_string().contains("正在处理同一张照片"),
        "{second_body}"
    );
    assert!(first.join("photo.jpg").exists());
    assert!(!second.join("photo.jpg").exists());
    assert!(!second.join("photo.jpg.xmp").exists());
}

#[tokio::test]
async fn legacy_location_endpoint_cannot_publish_an_unregistered_path() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let root = state.jobs.root();
    let first = root.join("first/photo.jpg");
    let second = root.join("second/photo.jpg");
    state.jobs.add_folder("photos", ".").unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    for path in [&first, &second] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"original").unwrap();
        std::fs::write(path.with_extension("jpg.xmp"), b"xmp preserved").unwrap();
    }
    state.store.ingest_original("photos",first.to_str().unwrap(),
        &json!({"contentHash":"hash","sizeBytes":8,"role":"jpeg_original"}),
        &json!({"photoID":id,"originalFilename":"photo.jpg","contentFingerprint":"hash","metadataFingerprint":"meta","rating":3,"flagState":"unflagged","tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"})
    ).unwrap();
    let app = router(state.clone());
    let route = "/libraries/photos/assets/duplicate-locations";
    let (status, body) = call(app.clone(), "GET", route, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"], json!([]));
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/libraries/photos/assets/{id}/location"),
        json!({"path":second}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (_, asset) = call(
        app,
        "GET",
        &format!("/libraries/photos/assets/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(asset["paths"], json!([first]));
    assert_eq!(asset["rating"], 3);
    for path in [&first, &second] {
        assert_eq!(std::fs::read(path).unwrap(), b"original");
        assert_eq!(
            std::fs::read(path.with_extension("jpg.xmp")).unwrap(),
            b"xmp preserved"
        );
    }
}

#[tokio::test]
async fn imports_deduplicate_skips_existing_group_and_rechecks_before_finish() {
    use sha2::{Digest, Sha256};
    for changed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        state.jobs.add_folder("photos", ".").unwrap();
        let root = state.jobs.root().to_path_buf();
        let original = root.join("existing.CR3");
        std::fs::write(&original, b"original").unwrap();
        let hash = keeps_server::media::hex(Sha256::digest(b"original"));
        state.store.ingest_original("photos", original.to_str().unwrap(),
            &json!({"contentHash":hash,"sizeBytes":8,"role":"raw_original"}),
            &json!({"originalFilename":"existing.CR3","contentFingerprint":hash,"metadataFingerprint":"test","rating":0,"flagState":"unflagged","tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"})
        ).unwrap();
        let app = router(state.clone());
        let batch = uuid::Uuid::new_v4();
        let file = uuid::Uuid::new_v4();
        let mut manifest = json!({"id":batch,"targetPath":root,"deduplicate":true,"workerID":"import-mac","files":[{
            "id":file,"relativePath":"card/IMG.CR3","size":8
        }]});
        let (status, prepared) = call(
            app.clone(),
            "POST",
            "/libraries/photos/imports",
            manifest.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{prepared}");
        assert_eq!(prepared["files"][0]["skipped"], false);
        upload_import_fixture(&app, batch, file, b"original").await;
        let stage = root.join(format!(".keeps-import-{batch}-{file}"));
        assert_eq!(std::fs::read(&stage).unwrap(), b"original");
        let (_, staged) = call(
            app.clone(),
            "POST",
            "/libraries/photos/imports",
            manifest.clone(),
        )
        .await;
        assert_eq!(staged["files"][0]["uploaded"], true);
        assert_eq!(staged["files"][0]["matched"], false);
        manifest["deduplicate"] = json!(false);
        assert_eq!(
            call(
                app.clone(),
                "POST",
                "/libraries/photos/imports",
                manifest.clone()
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        if changed {
            std::fs::write(root.join("existing.CR3"), b"modified").unwrap();
        }
        let finished = call(
            app.clone(),
            "POST",
            &format!("/libraries/photos/imports/{batch}/finish"),
            Value::Null,
        )
        .await;
        assert_eq!(
            finished.0,
            if changed {
                StatusCode::CONFLICT
            } else {
                StatusCode::OK
            },
            "{}",
            finished.1
        );
        if changed {
            assert_eq!(std::fs::read(&original).unwrap(), b"modified");
            assert!(stage.is_file());
            continue;
        }
        assert_eq!(std::fs::read(&original).unwrap(), b"original");
        assert!(!stage.exists());
        state.store.reconcile_cache().unwrap();
        let (status, claim) = call(
            app.clone(),
            "POST",
            "/libraries/photos/worker/claim",
            json!({"workerID":"import-mac", "importID":batch}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{claim}");
        assert_eq!(claim["task"]["filename"], "existing.CR3", "{claim}");
        manifest["deduplicate"] = json!(true);
        let (_, resumed) = call(app.clone(), "POST", "/libraries/photos/imports", manifest).await;
        assert_eq!(resumed["files"][0]["fileName"], "existing.CR3");
        assert_eq!(resumed["files"][0]["matched"], true);
        assert_eq!(resumed["files"][0]["skipped"], true);
        assert_eq!(resumed["files"][0]["uploaded"], true);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn task_summary_is_scoped_and_cache_rebuild_queues_manual_photo_work() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let folder = state.jobs.add_folder("photos", ".").unwrap();
    let id = seed(&state, &dir.path().canonicalize().unwrap(), "photo.jpg");
    state.store.reconcile_cache().unwrap();
    let db = rusqlite::Connection::open(dir.path().join("keeps/db/control_plane.sqlite")).unwrap();
    db.execute(
        "UPDATE media_cache SET status='ready',thumbnail='{}',standard='{}'",
        [],
    )
    .unwrap();
    let app = router(state.clone());
    let (status, body) = call(
        app.clone(),
        "GET",
        "/libraries/photos/task-status",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_object().unwrap().len(), 2);
    assert_eq!(body["automatic"]["remainingPhotos"], 0);
    assert_eq!(
        call(
            app.clone(),
            "GET",
            "/libraries/other/task-status",
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (status, body) = call(
        app.clone(),
        "POST",
        "/libraries/photos/cache-rebuild",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["requeued"], 1);
    let job = state.jobs.claim_photo_processing().unwrap().unwrap();
    assert_eq!(job.folder_id, folder.id);
    assert!(!job.refresh_metadata);
    assert!(job.rebuild_media);
    assert_eq!(
        db.query_row(
            "SELECT status FROM media_cache WHERE asset_id=?",
            [id],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "ready"
    );
    let (_, summary) = call(app, "GET", "/libraries/photos/task-status", Value::Null).await;
    assert_eq!(summary["longTask"]["kind"], "manual");
    assert_eq!(summary["automatic"]["remainingPhotos"], 0);
}

#[tokio::test]
async fn directory_trash_requires_exact_confirmation_and_protects_root() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state
        .jobs
        .add_folder("photos", state.jobs.root().to_str().unwrap())
        .unwrap();
    let source = state.jobs.root().join("folder");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("photo.raw"), b"unchanged").unwrap();
    let app = router(state.clone());
    for body in [
        json!({"path":source, "confirmationName":"folder ","requestID":uuid::Uuid::new_v4()}),
        json!({"path":state.jobs.root(), "confirmationName":"originals","requestID":uuid::Uuid::new_v4()}),
    ] {
        let (status, _) = call(
            app.clone(),
            "POST",
            "/libraries/photos/directories/trash",
            body,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(
        std::fs::read(source.join("photo.raw")).unwrap(),
        b"unchanged"
    );
}

#[tokio::test]
async fn directory_trash_returns_durable_task_and_status_without_running_native_program() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state
        .jobs
        .add_folder("photos", state.jobs.root().to_str().unwrap())
        .unwrap();
    let source = state.jobs.root().join("folder");
    std::fs::create_dir(&source).unwrap();
    state
        .store
        .initialize_original_root("photos", &source)
        .unwrap();
    let app = router(state);
    let id = uuid::Uuid::new_v4().to_string();
    let route = "/libraries/photos/directories/trash";
    let body = json!({"path":source,"confirmationName":"folder","requestID":id});
    let (status, task) = call(app.clone(), "POST", route, body.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(task["status"], "pending");
    assert_eq!(task["phase"], "waiting");
    let (status, duplicate) = call(app.clone(), "POST", route, body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(duplicate, task);
    let (status, read) = call(app.clone(), "GET", &format!("{route}/{id}"), json!(null)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read, task);
    let (status, _) = call(
        app.clone(),
        "POST",
        route,
        json!({"path":source,"confirmationName":"folder"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = call(
        app.clone(),
        "POST",
        route,
        json!({"path":source,"confirmationName":"folder","requestID":uuid::Uuid::new_v4()}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(
        app,
        "GET",
        &format!("{route}/{}", uuid::Uuid::new_v4()),
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(source.exists());
}

#[tokio::test]
async fn directory_rename_accepts_name_and_rejects_reused_request_for_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state
        .jobs
        .add_folder("photos", state.jobs.root().to_str().unwrap())
        .unwrap();
    let source = state.jobs.root().join("old");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("photo.raw"), b"original").unwrap();
    state
        .store
        .initialize_original_root("photos", &source)
        .unwrap();
    let app = router(state.clone());
    let id = uuid::Uuid::new_v4().to_string();
    let body = json!({"path":source,"parentPath":state.jobs.root(),"name":"new","requestID":id});
    let (status, task) = call(
        app.clone(),
        "POST",
        "/libraries/photos/directories/move-tasks",
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        task["destination"],
        state.jobs.root().join("new").to_str().unwrap()
    );
    let mut different = body.clone();
    different["name"] = json!("different");
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/photos/directories/move-tasks",
            different
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (status, moved) = call(
        app.clone(),
        "POST",
        "/libraries/photos/directories/move",
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(moved["path"], task["destination"]);
    assert_eq!(
        call(app, "POST", "/libraries/photos/directories/move", body).await,
        (StatusCode::OK, moved)
    );
    assert_eq!(
        std::fs::read(state.jobs.root().join("new/photo.raw")).unwrap(),
        b"original"
    );
    assert!(!source.exists());
}

#[tokio::test]
async fn directory_move_tasks_return_durable_progress_and_keep_sync_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state
        .jobs
        .add_folder("photos", state.jobs.root().to_str().unwrap())
        .unwrap();
    let source = state.jobs.root().join("queued");
    let parent = state.jobs.root().join("target");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&parent).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    state
        .store
        .initialize_original_root("photos", &source)
        .unwrap();
    state
        .store
        .initialize_original_root("photos", &parent)
        .unwrap();
    let app = router(state.clone());
    let body = json!({"path":source,"parentPath":parent,"requestID":id});
    let (status, task) = call(
        app.clone(),
        "POST",
        "/libraries/photos/directories/move-tasks",
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(task["status"], "pending");
    assert_eq!(task["phase"], "waiting");
    assert_eq!(task["destination"], parent.join("queued").to_str().unwrap());
    assert!(source.exists());
    assert_eq!(
        call(
            app.clone(),
            "GET",
            &format!("/libraries/photos/directories/move-tasks/{id}"),
            Value::Null
        )
        .await,
        (StatusCode::OK, task.clone())
    );
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/photos/directories/move-tasks",
            body
        )
        .await,
        (StatusCode::ACCEPTED, task)
    );
    let sync = state.jobs.root().join("legacy");
    std::fs::create_dir(&sync).unwrap();
    state
        .store
        .initialize_original_root("photos", &sync)
        .unwrap();
    let (status, result) = call(
        app,
        "POST",
        "/libraries/photos/directories/move",
        json!({"path":sync,"parentPath":parent,"requestID":uuid::Uuid::new_v4().to_string()}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["previousPath"], sync.to_str().unwrap());
    assert_eq!(result["path"], parent.join("legacy").to_str().unwrap());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = std::thread::spawn({
        let jobs = state.jobs.clone();
        let store = state.store.clone();
        let stop = stop.clone();
        move || keeps_server::directory_move::run(jobs, store, stop)
    });
    let app = router(state);
    let mut completed = false;
    for _ in 0..100 {
        let (status, task) = call(
            app.clone(),
            "GET",
            &format!("/libraries/photos/directories/move-tasks/{id}"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        if task["status"] == "completed" {
            completed = true;
            break;
        }
        if task["status"] == "failed" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    worker.join().unwrap().unwrap();
    assert!(
        completed,
        "background worker must finish without another submission"
    );
    assert!(parent.join("queued").exists());
    assert!(!source.exists());
}

#[tokio::test]
async fn browse_thumbnail_signed_download_and_stale_source_exclusion() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let id = seed(&state, dir.path(), "browse.jpg");
    state.store.reconcile_cache().unwrap();
    let generated = dir.path().join("browse.heic");
    let bytes = b"browse-object-transport-fixture";
    std::fs::write(&generated, bytes).unwrap();
    let object = state
        .previews
        .put_generated_role("photos", &id, "browse-hash", &generated, "browse")
        .unwrap();
    let source = dir.path().join("originals/browse.jpg");
    let standard = json!({"path":source,"width":4000,"height":3000,"version":"browse.jpg","sizeBytes":14,"mtimeNs":keeps_server::cache_pipeline::file_mtime(&source).unwrap()});
    let db = rusqlite::Connection::open(dir.path().join("keeps/db/control_plane.sqlite")).unwrap();
    let thumb = json!({"objectRef":object,"width":512,"height":384,"version":"preview-v1"});
    let version = format!("{}:browse-hash", keeps_server::browse_cache::SPEC);
    let browse = json!({"objectRef":object,"width":64,"height":48,"version":version,"spec":keeps_server::browse_cache::SPEC,"sourceThumbnailVersion":"preview-v1"});
    db.execute(
        "UPDATE media_cache SET status='ready',thumbnail=?,standard=?,browse_thumbnail=?",
        rusqlite::params![thumb.to_string(), standard.to_string(), browse.to_string()],
    )
    .unwrap();
    let app = router(state);
    let asset_path = format!("/libraries/photos/assets/{id}");
    let metadata_path = format!("/derivatives/{id}?role=browse&libraryID=photos");
    let unauthenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&metadata_path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    let (status, asset) = call(app.clone(), "GET", &asset_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{asset}");
    assert_eq!(asset["browseThumbnail"]["width"], 64);
    assert_eq!(asset["browseThumbnail"]["version"], version);
    let (status, metadata) = call(app.clone(), "GET", &metadata_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{metadata}");
    for key in ["width", "height", "version"] {
        assert_eq!(metadata[key], asset["browseThumbnail"][key]);
    }
    let url = url::Url::parse(metadata["downloadURL"].as_str().unwrap()).unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(url.path())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        bytes
    );
    assert_ne!(
        call(
            app.clone(),
            "GET",
            &format!("{}tampered", url.path()),
            Value::Null
        )
        .await
        .0,
        StatusCode::OK
    );
    db.execute(
        "UPDATE media_cache SET thumbnail=json_set(thumbnail,'$.version','preview-v2')",
        [],
    )
    .unwrap();
    assert_eq!(
        call(app.clone(), "GET", &metadata_path, Value::Null)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(
        call(app.clone(), "GET", &asset_path, Value::Null).await.1["browseThumbnail"].is_null()
    );
    db.execute(
        "UPDATE media_cache SET thumbnail=json_set(thumbnail,'$.version','preview-v1')",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE catalog_defaults SET content_hash='changed-original'",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE catalog_assets SET content_hash='changed-original'",
        [],
    )
    .unwrap();
    assert_eq!(
        call(app.clone(), "GET", &metadata_path, Value::Null)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(call(app, "GET", &asset_path, Value::Null).await.1["browseThumbnail"].is_null());
}

#[tokio::test]
async fn photo_move_tasks_are_durable_scoped_and_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let state = state(tmp.path());
    let app = router(state.clone());
    let root = state.jobs.root().to_str().unwrap();
    let request_id = uuid::Uuid::new_v4().to_string();
    let body = json!({"requestID":request_id,"assetIDs":[uuid::Uuid::new_v4().to_string()],"sourcePath":format!("{root}/source"),"parentPath":format!("{root}/target")});
    let path = "/libraries/photos/assets/move-tasks";
    let denied = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let (status, task) = call(app.clone(), "POST", path, body.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(task["id"], request_id);
    assert_eq!(task["status"], "pending");
    assert_eq!(task["assetIDs"], body["assetIDs"]);
    let (status, repeated) = call(app.clone(), "POST", path, body.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(repeated, task);
    let (status, read) = call(
        app.clone(),
        "GET",
        &format!("{path}/{request_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read, task);
    let restore_path = "/libraries/photos/assets/restore-move-tasks";
    assert_eq!(
        call(app.clone(), "POST", restore_path, body.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    let restore_id = uuid::Uuid::new_v4().to_string();
    let mut restore_request = body.clone();
    restore_request["requestID"] = json!(restore_id);
    let (status, restore) = call(app.clone(), "POST", restore_path, restore_request).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(restore["fromTrash"], true);
    assert_eq!(
        call(
            app.clone(),
            "GET",
            &format!("{path}/{restore_id}"),
            Value::Null
        )
        .await
        .1,
        restore
    );
    let mut conflict = body;
    conflict["parentPath"] = json!(format!("{root}/different"));
    assert_eq!(
        call(app.clone(), "POST", path, conflict).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            app,
            "GET",
            &format!("/libraries/other/assets/move-tasks/{request_id}"),
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn version_download_checks_membership_tracking_and_source_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = state(&root);
    let hash = "a".repeat(64);
    let path = root.join("originals/sample.ARW");
    std::fs::write(&path, b"raw bytes").unwrap();
    let snapshot = json!({"originalFilename":"sample.ARW","contentFingerprint":hash,"metadataFingerprint":"sample","rating":0,"tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"});
    let id = state
        .store
        .ingest_original(
            "photos",
            path.to_str().unwrap(),
            &json!({"contentHash":hash,"sizeBytes":9,"role":"raw_original"}),
            &snapshot,
        )
        .unwrap();
    let other = seed(&state, &root, "other.jpg");
    let folder = state.jobs.add_folder("photos", ".").unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let mtime = metadata
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    state
        .jobs
        .record_file(
            &folder.id,
            path.to_str().unwrap(),
            9,
            mtime,
            &id,
            &hash,
            None,
        )
        .unwrap();
    let app = router(state.clone());
    let route = format!("/libraries/photos/assets/{id}/versions/{hash}/download");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&route)
                .header("authorization", format!("Bearer {SIGNING_KEY}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "raw bytes"
    );
    assert_eq!(
        call(
            app.clone(),
            "GET",
            &format!("/libraries/photos/assets/{other}/versions/{hash}/download"),
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    std::fs::write(&path, b"changed raw bytes").unwrap();
    assert_eq!(
        call(app.clone(), "GET", &route, Value::Null).await.0,
        StatusCode::CONFLICT
    );
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        call(app.clone(), "GET", &route, Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
    let outside = root.join("outside.ARW");
    std::fs::write(&outside, b"raw bytes").unwrap();
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    assert_eq!(
        call(app, "GET", &route, Value::Null).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn rejected_trash_requires_auth_frozen_inventory_and_matching_count() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state
        .jobs
        .add_folder("photos", state.jobs.root().to_str().unwrap())
        .unwrap();
    let id = seed(&state, &dir.path().canonicalize().unwrap(), "rejected.jpg");
    state
        .store
        .patch_asset("photos", &id, &json!({"flagState":"rejected"}))
        .unwrap();
    let app = router(state.clone());
    let preview_path = "/libraries/photos/rejected-trash/preview";
    let unauthenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(preview_path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/other/rejected-trash/preview",
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (status, preview) = call(app.clone(), "POST", preview_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["count"], 1);
    assert_eq!(preview["status"], "draft");
    assert_eq!(preview["completedFiles"], 0);
    let task_path = format!(
        "/libraries/photos/rejected-trash/{}",
        preview["id"].as_str().unwrap()
    );
    assert_eq!(
        call(
            app.clone(),
            "POST",
            &task_path,
            json!({"confirmationCount":2})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(app.clone(), "GET", &task_path, Value::Null).await.1["status"],
        "draft"
    );
    let (status, submitted) = call(
        app.clone(),
        "POST",
        &task_path,
        json!({"confirmationCount":1}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
    assert_eq!(submitted["status"], "pending");
    assert_eq!(
        call(
            app.clone(),
            "POST",
            &task_path,
            json!({"confirmationCount":1})
        )
        .await
        .1["id"],
        preview["id"]
    );
    let (_, second) = call(app.clone(), "POST", preview_path, Value::Null).await;
    let second_path = format!(
        "/libraries/photos/rejected-trash/{}",
        second["id"].as_str().unwrap()
    );
    assert_eq!(
        call(
            app.clone(),
            "POST",
            &second_path,
            json!({"confirmationCount":1})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    state
        .store
        .patch_asset("photos", &id, &json!({"flagState":"picked"}))
        .unwrap();
    assert_eq!(
        call(
            app.clone(),
            "POST",
            &second_path,
            json!({"confirmationCount":1})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert!(dir.path().join("originals/rejected.jpg").exists());
}

#[tokio::test]
async fn keeps_trash_settings_and_emptying_use_authenticated_count_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    state
        .jobs
        .add_folder("photos", state.jobs.root().to_str().unwrap())
        .unwrap();
    let id = seed(&state, &dir.path().canonicalize().unwrap(), "trash.jpg");
    state.store.set_trashed("photos", &id, true).unwrap();
    let app = router(state.clone());
    let settings = "/libraries/photos/trash/settings";
    assert_eq!(
        call(app.clone(), "GET", settings, Value::Null).await,
        (StatusCode::OK, json!({"enabled":false,"retentionDays":30}))
    );
    for days in [0, 3651] {
        assert_eq!(
            call(
                app.clone(),
                "PUT",
                settings,
                json!({"enabled":true,"retentionDays":days})
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let policy = json!({"enabled":false,"retentionDays":45});
    assert_eq!(
        call(app.clone(), "PUT", settings, policy.clone()).await,
        (StatusCode::OK, policy.clone())
    );
    assert_eq!(
        call(app.clone(), "GET", settings, Value::Null).await.1,
        policy
    );
    let preview = "/libraries/photos/trash/preview";
    let unauthorized = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(preview)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let (status, task) = call(app.clone(), "POST", preview, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(task["count"], 1);
    let path = format!("/libraries/photos/trash/{}", task["id"].as_str().unwrap());
    assert_eq!(
        call(app.clone(), "POST", &path, json!({"confirmationCount":2}))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(app.clone(), "POST", &path, json!({"confirmationCount":1}))
            .await
            .0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        call(app.clone(), "GET", &path, Value::Null).await.1["status"],
        "pending"
    );
    assert_eq!(
        call(app, "GET", "/libraries/photos/task-status", Value::Null)
            .await
            .1["longTask"]["kind"],
        "trash"
    );
    assert!(dir.path().join("originals/trash.jpg").exists());
}

#[tokio::test]
async fn tag_library_requires_authentication_and_validates_atomic_additions() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state(dir.path()));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/libraries/photos/tags")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"tags":["private"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/other/tags",
            json!({"tags":["wrong-library"]})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/photos/tags",
            json!({"tags":["旅行", " 旅行 "]})
        )
        .await,
        (StatusCode::OK, json!({"tags":["旅行"]}))
    );
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/libraries/photos/tags",
            json!({"tags":["new", " "]})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(app, "GET", "/libraries/photos/tags", Value::Null).await,
        (StatusCode::OK, json!({"tags":["旅行"]}))
    );
}

#[tokio::test]
async fn playback_streams_ranges_and_revalidates_original() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = state(&root);
    let path = root.join("originals/sample.MP4");
    let content = b"0123456789abcdef";
    std::fs::write(&path, content).unwrap();
    let hash = "a".repeat(64);
    let id = state.store.ingest_original("photos", path.to_str().unwrap(),
        &json!({"contentHash":hash,"sizeBytes":16,"role":"video_original"}),
        &json!({"originalFilename":"sample.MP4","contentFingerprint":hash,"metadataFingerprint":"sample","rating":0,"tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"})).unwrap();
    let folder = state.jobs.add_folder("photos", ".").unwrap();
    let mtime = std::fs::metadata(&path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    state
        .jobs
        .record_file(
            &folder.id,
            path.to_str().unwrap(),
            16,
            mtime,
            &id,
            &hash,
            None,
        )
        .unwrap();
    let app = router(state.clone());
    let descriptor = format!("/libraries/photos/assets/{id}/versions/{hash}/playback");
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&descriptor)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let (status, descriptor) = call(app.clone(), "GET", &descriptor, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let url = descriptor["playbackURL"].as_str().unwrap();
    let route = url.strip_prefix("http://localhost").unwrap();
    for (method, range, if_range, status, expected) in [
        ("GET", None, None, StatusCode::OK, &content[..]),
        (
            "GET",
            Some("bytes=0-1"),
            None,
            StatusCode::PARTIAL_CONTENT,
            &content[..2],
        ),
        (
            "GET",
            Some("bytes=10-"),
            None,
            StatusCode::PARTIAL_CONTENT,
            &content[10..],
        ),
        (
            "GET",
            Some("bytes=-3"),
            None,
            StatusCode::PARTIAL_CONTENT,
            &content[13..],
        ),
        (
            "GET",
            Some("bytes=3-5"),
            Some("\"different\""),
            StatusCode::OK,
            &content[..],
        ),
        ("GET", Some("items=3-5"), None, StatusCode::OK, &content[..]),
        ("HEAD", None, None, StatusCode::OK, &content[..0]),
        (
            "HEAD",
            Some("bytes=3-5"),
            None,
            StatusCode::OK,
            &content[..0],
        ),
    ] {
        let mut request = Request::builder().method(method).uri(route);
        if let Some(range) = range {
            request = request.header("range", range);
        }
        if let Some(value) = if_range {
            request = request.header("if-range", value);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["content-type"], "video/mp4");
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_eq!(response.headers()["etag"], format!("\"{hash}\""));
        if method == "HEAD" {
            assert_eq!(response.headers()["content-length"], "16");
        }
        if status == StatusCode::OK {
            assert!(response.headers().get("content-range").is_none());
        }
        if range == Some("bytes=0-1") {
            assert_eq!(response.headers()["content-range"], "bytes 0-1/16");
        }
        assert_eq!(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            expected
        );
    }
    for range in ["bytes=16-", "bytes=3-2", "bytes=0-1,3-4", "bytes=-0"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(route)
                    .header("range", range)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()["content-range"], "bytes */16");
    }
    std::fs::write(&path, b"changed").unwrap();
    assert_eq!(
        call(app.clone(), "GET", route, Value::Null).await.0,
        StatusCode::CONFLICT
    );
    state.jobs.remove_folder(&folder.id).unwrap();
    assert_eq!(
        call(app, "GET", route, Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
}

mod api_auth {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, get_current_timestamp};
    use keeps_server::api::{CloudAuth, router_with_cloud};
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    fn keypair() -> (EncodingKey, Vec<u8>) {
        let private = Command::new("openssl")
            .args(["genpkey", "-algorithm", "ED25519", "-outform", "DER"])
            .output()
            .unwrap();
        assert!(private.status.success());
        let mut export = Command::new("openssl")
            .args(["pkey", "-inform", "DER", "-pubout", "-outform", "DER"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        export
            .stdin
            .take()
            .unwrap()
            .write_all(&private.stdout)
            .unwrap();
        let public = export.wait_with_output().unwrap();
        assert!(public.status.success());
        (
            EncodingKey::from_ed_der(&private.stdout),
            public.stdout[public.stdout.len() - 32..].to_vec(),
        )
    }

    #[test]
    fn configuration_requires_both_values_and_valid_format() {
        let (_, public) = keypair();
        let key = URL_SAFE_NO_PAD.encode(public);
        assert!(CloudAuth::parse(None, None).unwrap().is_none());
        assert!(CloudAuth::parse(Some(&key), None).is_err());
        assert!(CloudAuth::parse(None, Some("cloud")).is_err());
        for id in ["", " ", "two/parts"] {
            assert!(CloudAuth::parse(Some(&key), Some(id)).is_err());
        }
        for invalid in ["", "invalid!", "c2hvcnQ", &format!("{key}=")] {
            assert!(CloudAuth::parse(Some(invalid), Some("cloud")).is_err());
        }
    }

    async fn status(app: &axum::Router, library: &str, token: &str) -> StatusCode {
        app.clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/libraries/{library}/assets"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn bearer_tokens_require_the_configured_key_claims_and_library() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (private, public) = keypair();
        let cloud =
            CloudAuth::parse(Some(&URL_SAFE_NO_PAD.encode(&public)), Some("cloud")).unwrap();
        let app = router_with_cloud(state.clone(), cloud);
        let local = router(state);
        let now = get_current_timestamp();
        let claims = json!({"iss":"https://keeps.moderns.dev", "aud":"cloud", "sub":"account",
                            "iat":now, "exp":now+86400});
        let sign =
            |claims: &Value| encode(&Header::new(Algorithm::EdDSA), claims, &private).unwrap();
        let token = sign(&claims);
        for server in [&local, &app] {
            assert_eq!(status(server, "photos", SIGNING_KEY).await, StatusCode::OK);
        }
        assert_eq!(
            status(&local, "photos", &token).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status(&app, "photos", &token).await, StatusCode::OK);
        assert_eq!(status(&app, "other", &token).await, StatusCode::NOT_FOUND);
        let mut recent = claims.clone();
        recent["exp"] = json!(now - 20);
        assert_eq!(status(&app, "photos", &sign(&recent)).await, StatusCode::OK);
        for (field, wrong) in [
            ("iss", json!("other")),
            ("aud", json!("other")),
            ("exp", json!(now - 120)),
            ("sub", json!(" ")),
        ] {
            let mut invalid = claims.clone();
            invalid[field] = wrong;
            assert_eq!(
                status(&app, "photos", &sign(&invalid)).await,
                StatusCode::UNAUTHORIZED,
                "{field}"
            );
            invalid.as_object_mut().unwrap().remove(field);
            assert_eq!(
                status(&app, "photos", &sign(&invalid)).await,
                StatusCode::UNAUTHORIZED,
                "missing {field}"
            );
        }
        let unsigned = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let hs256 = |key| {
            encode(
                &Header::new(Algorithm::HS256),
                &claims,
                &EncodingKey::from_secret(key).unwrap(),
            )
            .unwrap()
        };
        for invalid in [
            unsigned,
            hs256(&public),
            hs256(SIGNING_KEY.as_bytes()),
            encode(&Header::new(Algorithm::EdDSA), &claims, &keypair().0).unwrap(),
        ] {
            assert_eq!(
                status(&app, "photos", &invalid).await,
                StatusCode::UNAUTHORIZED
            );
        }
    }
}
