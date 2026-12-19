//! Explicit, copy-only imports. A complete verified file is published without replacement.
use crate::{
    api::{ApiError, AppState},
    jobs::Jobs,
    store::{Store, StoreError},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    routing::{post, put},
};
use http_body_util::BodyExt;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Component, Path as FsPath},
    sync::Arc,
};
use tokio::io::AsyncWriteExt;
mod planning;
mod repair;
use planning::{group_suffixes, plan_batch};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InputFile {
    pub id: String,
    pub relative_path: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Prepare {
    pub id: String,
    pub target_path: String,
    #[serde(default)]
    pub deduplicate: bool,
    #[serde(default)]
    pub preserve_structure: bool,
    pub files: Vec<InputFile>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct File {
    #[serde(flatten)]
    input: InputFile,
    file_name: String,
    #[serde(default)]
    awaiting_plan: bool,
    #[serde(default)]
    identity_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    received_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    source_identity_tags: serde_json::Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    matched_photo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unverified_duplicate_assets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repair: Option<repair::Repair>,
    #[serde(default)]
    skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duplicate_path: Option<String>,
    #[serde(default)]
    matched: bool,
    #[serde(default)]
    publication_pending: bool,
    #[serde(default)]
    digest_stamp: Option<DigestStamp>,
    uploaded: bool,
    published: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Batch {
    id: String,
    target_path: String,
    #[serde(default)]
    deduplicate: bool,
    #[serde(default)]
    preserve_structure: bool,
    files: Vec<File>,
    finished: bool,
    #[serde(default)]
    finish_requested: bool,
    #[serde(default)]
    finish_error: Option<String>,
    job_id: Option<String>,
    #[serde(default)]
    group_jobs: BTreeMap<String, String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct DigestStamp {
    size: u64,
    device: u64,
    inode: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl DigestStamp {
    fn read(path: &FsPath) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        ensure!(metadata.is_file(), "digest source is not a regular file");
        Ok(Self {
            size: metadata.len(),
            device: metadata.dev(),
            inode: metadata.ino(),
            mtime: metadata.mtime(),
            mtime_ns: metadata.mtime_nsec(),
            ctime: metadata.ctime(),
            ctime_ns: metadata.ctime_nsec(),
        })
    }
}
fn save_digest(
    db: &rusqlite::Connection,
    library: &str,
    path: &FsPath,
    hash: &str,
    stamp: &DigestStamp,
) -> Result<()> {
    db.execute("INSERT INTO import_file_digests(library_id,path,sha256,stamp) VALUES(?,?,?,?) ON CONFLICT(library_id,path) DO UPDATE SET sha256=excluded.sha256,stamp=excluded.stamp",
        params![library,path.to_string_lossy(),hash,serde_json::to_string(stamp)?])?;
    Ok(())
}
// Ctime and inode also invalidate edits that preserve file size and modification time.
pub(crate) fn file_digest(jobs: &Jobs, library: &str, path: &FsPath) -> Result<String> {
    let before = DigestStamp::read(path)?;
    let cached: Option<(String, String)> = jobs
        .db
        .lock()
        .unwrap()
        .query_row(
            "SELECT sha256,stamp FROM import_file_digests WHERE library_id=? AND path=?",
            params![library, path.to_string_lossy()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((hash, stamp)) = cached
        && serde_json::from_str::<DigestStamp>(&stamp)? == before
    {
        return Ok(hash);
    }
    let hash = crate::media::sha256_file(path)?;
    ensure!(
        DigestStamp::read(path)? == before,
        "file changed while computing content digest"
    );
    save_digest(&jobs.db.lock().unwrap(), library, path, &hash, &before)?;
    Ok(hash)
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    StoreError {
        status: 422,
        code: "invalid_import".into(),
        message: message.into(),
    }
    .into()
}
fn conflict(message: impl Into<String>) -> anyhow::Error {
    StoreError {
        status: 409,
        code: "import_conflict".into(),
        message: message.into(),
    }
    .into()
}
fn uuid(value: &str) -> Result<String> {
    uuid::Uuid::parse_str(value)
        .map(|v| v.to_string())
        .map_err(|_| invalid("invalid UUID"))
}
fn load(db: &rusqlite::Connection, library: &str, id: &str) -> Result<Batch> {
    let id = uuid(id)?;
    let raw: Option<String> = db
        .query_row(
            "SELECT manifest FROM imports WHERE id=? AND library_id=?",
            params![id, library],
            |r| r.get(0),
        )
        .optional()?;
    serde_json::from_str(&raw.ok_or_else(|| invalid("import batch not found"))?)
        .context("read import manifest")
}
fn save(db: &rusqlite::Connection, library: &str, batch: &Batch) -> Result<()> {
    db.execute("INSERT INTO imports(id,library_id,manifest) VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET manifest=excluded.manifest", params![batch.id,library,serde_json::to_string(batch)?])?;
    Ok(())
}
fn target(jobs: &Jobs, library: &str, path: &str) -> Result<std::path::PathBuf> {
    let path = jobs
        .validate_path(FsPath::new(path))
        .map_err(|e| invalid(format!("{e:#}")))?;
    ensure!(
        jobs.folders()?
            .iter()
            .any(|f| f.active && f.library_id == library && path.starts_with(&f.path)),
        invalid("target must be inside an active tracked folder")
    );
    Ok(path)
}
// Both IMG.xmp and IMG.RAW.xmp follow the same source stem as IMG.RAW.
fn group(file: &InputFile) -> Result<(String, String, String)> {
    let path = FsPath::new(&file.relative_path);
    ensure!(
        !path.is_absolute() && path.components().all(|c| matches!(c, Component::Normal(_))),
        invalid("source path must be relative without dot components")
    );
    ensure!(
        !file.relative_path.contains('\\') && !file.relative_path.contains('\0'),
        invalid("invalid source path")
    );
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("source filename")?;
    ensure!(
        !name.starts_with('.'),
        invalid("hidden files cannot be imported")
    );
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    ensure!(
        crate::media::is_raw(path)
            || crate::media::is_video(path)
            || ["jpg", "jpeg", "heif", "heic", "hif", "xmp"].contains(&ext.as_str()),
        invalid("only RAW, JPEG, HEIF, video and associated XMP are supported")
    );
    let mut stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("source stem")?;
    if ext == "xmp" {
        let p = FsPath::new(stem);
        if crate::media::is_raw(p)
            || crate::media::is_video(p)
            || p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                ["jpg", "jpeg", "heif", "heic", "hif"].contains(&e.to_ascii_lowercase().as_str())
            })
        {
            stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .context("sidecar stem")?;
        }
    }
    ensure!(!stem.is_empty(), invalid("empty filename stem"));
    let key = path
        .parent()
        .unwrap_or(FsPath::new(""))
        .join(stem.to_lowercase())
        .to_string_lossy()
        .to_string();
    Ok((key, stem.to_owned(), name[stem.len()..].to_owned()))
}
fn existing_batch(
    db: &rusqlite::Connection,
    library: &str,
    input: &Prepare,
    destination: &FsPath,
) -> Result<Option<Batch>> {
    let existing: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM imports WHERE id=?)",
        [&input.id],
        |r| r.get(0),
    )?;
    if existing {
        let batch = load(db, library, &input.id)?;
        let original: Vec<_> = batch.files.iter().map(|f| f.input.clone()).collect();
        let mut actual = input.files.clone();
        let mut original = original;
        original.sort_by(|a, b| a.id.cmp(&b.id));
        actual.sort_by(|a, b| a.id.cmp(&b.id));
        ensure!(
            batch.target_path == destination.to_string_lossy()
                && batch.deduplicate == input.deduplicate
                && batch.preserve_structure == input.preserve_structure
                && original == actual,
            conflict("batch ID already belongs to another manifest")
        );
        return Ok(Some(batch));
    }
    Ok(None)
}
fn prepare(jobs: &Jobs, library: &str, mut input: Prepare) -> Result<Batch> {
    let _guard = jobs.directory_mutation.read().unwrap();
    crate::directory_move::ensure_reconciled(jobs)?;
    ensure!(
        uuid::Uuid::parse_str(&input.id).is_ok(),
        invalid("invalid batch UUID")
    );
    ensure!(
        !input.files.is_empty() && input.files.len() <= 10000,
        invalid("batch must contain 1 to 10000 files")
    );
    input.id = uuid(&input.id)?;
    for file in &mut input.files {
        file.id = uuid(&file.id)?;
    }
    let destination = target(jobs, library, &input.target_path)?;
    let mut groups: BTreeMap<String, Vec<(InputFile, String, String)>> = BTreeMap::new();
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    for file in &input.files {
        ensure!(
            uuid::Uuid::parse_str(&file.id).is_ok()
                && ids.insert(&file.id)
                && paths.insert(&file.relative_path),
            invalid("file IDs and source paths must be unique")
        );
        ensure!(
            file.size > 0
                && file.size <= 8 * 1024 * 1024 * 1024
                && file.sha256.as_ref().is_none_or(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                }),
            invalid("invalid size or SHA256")
        );
        let (key, stem, suffix) = group(file)?;
        groups
            .entry(key)
            .or_default()
            .push((file.clone(), stem, suffix));
    }
    if let Some(batch) = existing_batch(&jobs.db.lock().unwrap(), library, &input, &destination)? {
        return Ok(batch);
    }
    let mut files = Vec::with_capacity(input.files.len());
    for entries in groups.into_values() {
        group_suffixes(&entries)?;
        if input.preserve_structure {
            let parent = FsPath::new(&entries[0].0.relative_path)
                .parent()
                .context("source parent")?;
            import_directory(&destination, parent, false)?;
        }
        for (input, _, _) in entries {
            files.push(File {
                file_name: input.relative_path.clone(),
                input,
                awaiting_plan: true,
                identity_pending: false,
                received_sha256: None,
                source_identity_tags: Default::default(),
                matched_photo_id: None,
                unverified_duplicate_assets: Vec::new(),
                repair: None,
                skipped: false,
                duplicate_path: None,
                matched: false,
                publication_pending: false,
                digest_stamp: None,
                uploaded: false,
                published: false,
            });
        }
    }
    let batch = Batch {
        id: input.id,
        target_path: destination.to_string_lossy().to_string(),
        deduplicate: input.deduplicate,
        preserve_structure: input.preserve_structure,
        files,
        finished: false,
        finish_requested: false,
        finish_error: None,
        job_id: None,
        group_jobs: BTreeMap::new(),
    };
    save(&jobs.db.lock().unwrap(), library, &batch)?;
    Ok(batch)
}
// Walk each ancestor without following symlinks, including when a directory was
// added after prepare. Excluded scanner directories cannot contain imports.
fn import_directory(root: &FsPath, relative: &FsPath, create: bool) -> Result<std::path::PathBuf> {
    let mut path = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid(
                "destination directory must be relative without dot components",
            ));
        };
        let name_text = name.to_string_lossy();
        ensure!(
            !name_text.starts_with('.')
                && !name_text.eq_ignore_ascii_case("@eaDir")
                && !name_text.eq_ignore_ascii_case("#recycle")
                && name_text.len() <= 255,
            invalid("excluded or invalid destination directory")
        );
        path.push(name);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                conflict("destination parent must be a directory without symlinks")
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if create {
                    match std::fs::create_dir(&path) {
                        Ok(()) => {
                            std::fs::File::open(path.parent().context("destination parent")?)?
                                .sync_all()?
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            let metadata = std::fs::symlink_metadata(&path)?;
                            ensure!(
                                metadata.is_dir() && !metadata.file_type().is_symlink(),
                                conflict("destination parent must be a directory without symlinks")
                            );
                        }
                        Err(error) => return Err(error).context("create import directory"),
                    }
                }
            }
            Err(error) => return Err(error).context("inspect import directory"),
        }
    }
    Ok(path)
}

struct DestinationFile {
    name: String,
    digest: String,
    size: Option<i64>,
}

fn destination_files(
    db: &rusqlite::Connection,
    library: &str,
    path: &FsPath,
) -> Result<Vec<DestinationFile>> {
    let directory = path
        .to_str()
        .context("destination directory must be UTF-8")?;
    let stem = directory.trim_end_matches('/');
    let directory = if stem.is_empty() { "/" } else { stem };
    let mut query = db.prepare_cached(
        "SELECT p.basename,p.content_hash,f.size FROM catalog_physical_files p
         LEFT JOIN catalog_files f ON f.library_id=p.library_id AND f.asset_id=p.asset_id
           AND f.content_hash=p.content_hash AND f.role=p.role AND f.holder='keeps-nas'
         WHERE p.library_id=?1 AND p.path>=?2 AND p.path<?3 AND p.directory=?4
         ORDER BY p.path",
    )?;
    Ok(query
        .query_map(
            params![library, format!("{stem}/"), format!("{stem}0"), directory],
            |row| {
                Ok(DestinationFile {
                    name: row.get(0)?,
                    digest: row.get(1)?,
                    size: row.get(2)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?)
}

type ExistingGroups<'a> = BTreeMap<String, BTreeMap<String, (&'a DestinationFile, String)>>;
fn existing_groups(files: &[DestinationFile]) -> ExistingGroups<'_> {
    let mut groups = ExistingGroups::new();
    for file in files {
        let input = InputFile {
            id: String::new(),
            relative_path: file.name.clone(),
            size: 0,
            sha256: None,
        };
        if let Ok((key, stem, suffix)) = group(&input) {
            groups
                .entry(key)
                .or_default()
                .insert(suffix.to_lowercase(), (file, stem));
        }
    }
    groups
}
// A whole source group follows an existing original only when every overlapping
// companion agrees, so a differing sidecar can never attach to the wrong original.
fn matching_existing_group(
    entries: &[(InputFile, String, String)],
    suffixes: &[String],
    pending_names: &HashSet<String>,
    occupied: &HashSet<String>,
    groups: &ExistingGroups<'_>,
) -> Option<Vec<(String, bool)>> {
    for existing in groups.values() {
        let mut anchor = None;
        let mut matches = true;
        for ((input, _, _), suffix) in entries.iter().zip(suffixes) {
            if let Some((file, stem)) = existing.get(&suffix.to_lowercase()) {
                if pending_names.contains(&file.name.to_lowercase())
                    || file
                        .size
                        .is_some_and(|size| u64::try_from(size).ok() != Some(input.size))
                    || Some(&file.digest) != input.sha256.as_ref()
                {
                    matches = false;
                    break;
                }
                if !suffix.to_ascii_lowercase().ends_with(".xmp") {
                    anchor = Some(stem.clone());
                }
            }
        }
        if !matches {
            continue;
        }
        let Some(stem) = anchor else {
            continue;
        };
        let mut result = Vec::new();
        for suffix in suffixes {
            if let Some((file, _)) = existing.get(&suffix.to_lowercase()) {
                result.push((file.name.clone(), true));
            } else {
                let name = suffix
                    .strip_suffix(".xmp")
                    .and_then(|original_suffix| existing.get(&original_suffix.to_lowercase()))
                    .map(|(file, _)| format!("{}.xmp", file.name))
                    .unwrap_or_else(|| format!("{stem}{suffix}"));
                if occupied.contains(&name.to_lowercase())
                    || pending_names.contains(&name.to_lowercase())
                    || name.len() > 255
                {
                    matches = false;
                    break;
                }
                result.push((name, false));
            }
        }
        if matches {
            return Some(result);
        }
    }
    None
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .merge(repair::router())
        .route(
            "/libraries/{library}/imports",
            post(prepare_handler).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/libraries/{library}/imports/{batch}/files/{file}",
            put(upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/libraries/{library}/imports/{batch}/finish",
            post(finish).get(finish_status),
        )
        .route(
            "/libraries/{library}/imports/{batch}/heartbeat",
            post(compute_heartbeat),
        )
}
async fn prepare_handler(
    State(state): State<Arc<AppState>>,
    Path(library): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let batch = tokio::task::spawn_blocking(move || -> Result<Batch> {
        let _guard = state.jobs.import_mutation.lock().unwrap();
        let input: Prepare = serde_json::from_value(body.clone())?;
        let batch = prepare(&state.jobs, &library, input)?;
        if let Some(worker) = body["workerID"].as_str() {
            reserve_compute(&state.store, &library, &batch, Some(worker))?;
        }
        Ok(batch)
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(Json(
        serde_json::to_value(batch).map_err(anyhow::Error::from)?,
    ))
}
fn reserve_import_match(
    db: &rusqlite::Connection,
    library: &str,
    batch: &Batch,
    group: &str,
    kind: &str,
    value: &str,
    file: &File,
) -> Result<()> {
    let path = FsPath::new(&batch.target_path).join(&file.file_name);
    let path = path.to_str().context("UTF-8 import path")?;
    let sha256 = file
        .received_sha256
        .as_deref()
        .context("matched original lacks digest")?;
    let reserved = db.execute(
        "INSERT INTO import_match_claims(library_id,kind,value,batch_id,group_id,path,sha256) VALUES(?,?,?,?,?,?,?) ON CONFLICT(library_id,kind,value) DO UPDATE SET batch_id=excluded.batch_id WHERE batch_id=excluded.batch_id",
        params![library,kind,value,batch.id,group,path,sha256],
    )?;
    ensure!(
        reserved == 1,
        conflict("已有导入任务正在处理同一张照片，请在该任务完成后重试")
    );
    Ok(())
}

#[derive(Default)]
struct DuplicateCheck {
    path: Option<String>,
    unverified_assets: Vec<String>,
}

fn retained_file_size(path: &FsPath) -> Result<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file().then_some(meta.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("检查重复候选文件 {}", path.display())),
    }
}

fn retained_group_matches(
    jobs: &Jobs,
    db: &rusqlite::Connection,
    library: &str,
    asset: &str,
    location: &FsPath,
    inputs: &[InputFile],
) -> Result<bool> {
    if retained_file_size(location)?.is_none() {
        return Ok(false);
    }
    let parent = location.parent().context("missing duplicate directory")?;
    let mut needed = HashSet::new();
    for input in inputs
        .iter()
        .filter(|f| !f.relative_path.to_ascii_lowercase().ends_with(".xmp"))
    {
        needed.insert((
            input.size,
            input
                .sha256
                .as_deref()
                .context("missing verified original digest")?
                .to_owned(),
        ));
    }
    let sizes: HashSet<_> = needed.iter().map(|(size, _)| *size).collect();
    let mut query =
        db.prepare_cached("SELECT path FROM catalog_paths WHERE library_id=? AND asset_id=?")?;
    for path in query.query_map(params![library, asset], |r| r.get::<_, String>(0))? {
        let path = std::path::PathBuf::from(path?);
        if path.parent() != Some(parent) {
            continue;
        }
        let Some(size) = retained_file_size(&path)? else {
            continue;
        };
        if sizes.contains(&size) {
            needed.remove(&(size, file_digest(jobs, library, &path)?));
        }
        if needed.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn cross_directory_duplicate(
    jobs: &Jobs,
    store: &Store,
    library: &str,
    destination: &FsPath,
    inputs: &[InputFile],
    photo_id: Option<uuid::Uuid>,
) -> Result<DuplicateCheck> {
    let db = store.read()?;
    let mut candidates = BTreeMap::new();
    if let Some(photo_id) = photo_id {
        let location: Option<(String, String)> = db
            .query_row(
                "SELECT i.asset_id,l.path FROM catalog_identity_aliases i
             JOIN catalog_asset_locations l USING(library_id,asset_id)
             JOIN catalog_assets a ON a.library_id=i.library_id AND a.id=i.asset_id
             WHERE i.library_id=? AND i.root_id=? AND a.trashed=0",
                params![library, photo_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        candidates.extend(location);
    }
    let mut query = db.prepare_cached("SELECT DISTINCT a.id,l.path FROM catalog_files f
        JOIN catalog_paths p USING(library_id,asset_id,content_hash,role)
        JOIN catalog_assets a ON a.library_id=p.library_id AND a.id=p.asset_id
        JOIN catalog_asset_locations l ON l.library_id=p.library_id AND l.asset_id=p.asset_id
        WHERE f.library_id=? AND f.content_hash=? AND f.holder='keeps-nas' AND f.availability='online' AND a.trashed=0")?;
    for input in inputs
        .iter()
        .filter(|f| !f.relative_path.to_ascii_lowercase().ends_with(".xmp"))
    {
        for row in query.query_map(params![library, input.sha256], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })? {
            let (asset, location) = row?;
            candidates.insert(asset, location);
        }
    }
    let mut check = DuplicateCheck::default();
    let mut verified = None;
    for (asset, location) in candidates {
        let path = FsPath::new(&location);
        if retained_group_matches(jobs, &db, library, &asset, path, inputs)? {
            ensure!(
                verified.is_none(),
                conflict("匹配到多个已登记的照片，请核对后重试")
            );
            verified = Some(location);
        } else if path.parent() != Some(destination) {
            check.unverified_assets.push(asset);
        }
    }
    check.path = verified.filter(|path| FsPath::new(path).parent() != Some(destination));
    Ok(check)
}

fn resume_pipeline(state: &AppState, library: &str, id: &str) -> Result<()> {
    let batch = load(&state.jobs.db.lock().unwrap(), library, id)?;
    let mut replacements = BTreeMap::new();
    for (group, job_id) in &batch.group_jobs {
        if let Some(job) = state
            .jobs
            .job(job_id)?
            .filter(|job| job.status == "failed" || job.status == "cancelled" || job.failed > 0)
        {
            let retry = state
                .jobs
                .enqueue_manual_file(&job.folder_id, FsPath::new(&job.path))?;
            replacements.insert(group.clone(), retry.id);
        }
    }
    let paths: Vec<_> = batch
        .files
        .iter()
        .filter(|file| file.published)
        .map(|file| {
            file.duplicate_path.clone().unwrap_or_else(|| {
                FsPath::new(&batch.target_path)
                    .join(&file.file_name)
                    .to_string_lossy()
                    .into_owned()
            })
        })
        .collect();
    state.store.lock()?.execute("UPDATE media_cache SET status=CASE WHEN status='failed' THEN 'pending' ELSE status END,attempts=CASE WHEN status='failed' THEN 0 ELSE attempts END,available_at=0,last_error=NULL,browse_attempts=0,browse_available_at=0,browse_last_error=NULL WHERE library_id=?1 AND asset_id IN (SELECT p.asset_id FROM json_each(?2) wanted CROSS JOIN catalog_paths p ON p.library_id=?1 AND p.path=wanted.value) AND (status='failed' OR browse_attempts>=4)",params![library,serde_json::to_string(&paths)?])?;
    let db = state.jobs.db.lock().unwrap();
    let mut current = load(&db, library, id)?;
    if let Some((group, _)) = batch
        .group_jobs
        .iter()
        .find(|(_, job)| Some(*job) == current.job_id.as_ref())
        && let Some(retry) = replacements.get(group)
    {
        current.job_id = Some(retry.clone());
    }
    current.group_jobs.extend(replacements);
    current.finish_error = None;
    save(&db, library, &current)?;
    Ok(())
}

fn reserve_compute(
    store: &Store,
    library: &str,
    batch: &Batch,
    worker: Option<&str>,
) -> Result<()> {
    let mut db = store.lock()?;
    let tx = db.transaction()?;
    let lease: Option<(String, i64)> = tx.query_row(
        "SELECT worker_id,max(expires_at) FROM import_compute_leases WHERE library_id=? AND batch_id=? GROUP BY worker_id",
        params![library,batch.id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
    let (owner, expires_at) = match worker {
        Some(worker) => {
            ensure!(
                !worker.is_empty() && worker.len() <= 128,
                invalid("invalid workerID")
            );
            ensure!(
                lease.as_ref().is_none_or(|(owner, _)| owner == worker),
                conflict("import compute owner changed")
            );
            let expires = tx.query_row(
                "SELECT unixepoch()+?",
                [crate::remote_worker::IMPORT_LEASE],
                |row| row.get(0),
            )?;
            (worker.to_owned(), expires)
        }
        None => match lease {
            Some(lease) => lease,
            None => return Ok(()),
        },
    };
    tx.execute(
        "DELETE FROM import_compute_leases WHERE library_id=? AND batch_id=?",
        params![library, batch.id],
    )?;
    let root = FsPath::new(&batch.target_path);
    for file in batch
        .files
        .iter()
        .filter(|f| f.duplicate_path.is_none() && crate::media::is_photo(FsPath::new(&f.file_name)))
    {
        let path = if file.awaiting_plan {
            staging(root, &batch.id, &file.input.id)
        } else {
            root.join(&file.file_name)
        };
        tx.execute(
            "INSERT INTO import_compute_leases VALUES(?,?,?,?,?) ON CONFLICT(library_id,batch_id,path) DO NOTHING",
            params![library, batch.id, path.to_string_lossy(), owner, expires_at],
        )?;
    }
    tx.commit()?;
    Ok(())
}
async fn compute_heartbeat(
    State(state): State<Arc<AppState>>,
    Path((library, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        tokio::task::spawn_blocking(move || -> Result<Value> {
            let worker = body["workerID"].as_str().ok_or_else(|| invalid("workerID required"))?;
            ensure!(!worker.is_empty() && worker.len() <= 128, invalid("invalid workerID"));
            let batch_id = uuid(&id)?;
            let count = state.store.lock()?.execute(
                "UPDATE import_compute_leases SET expires_at=unixepoch()+? WHERE library_id=? AND batch_id=? AND worker_id=?",
                params![crate::remote_worker::IMPORT_LEASE, library, batch_id, worker])?;
            if count == 0 {
                let _guard = state.jobs.import_mutation.lock().unwrap();
                let batch = load(&state.jobs.db.lock().unwrap(), &library, &batch_id)?;
                reserve_compute(&state.store, &library, &batch, Some(worker))?;
            }
            Ok(json!({"leaseSeconds":crate::remote_worker::IMPORT_LEASE}))
        })
        .await
        .map_err(anyhow::Error::from)??,
    ))
}
async fn upload(
    State(state): State<Arc<AppState>>,
    Path((library, id, file_id)): Path<(String, String, String)>,
    headers: axum::http::HeaderMap,
    mut body: Body,
) -> Result<Json<Value>, ApiError> {
    let source_hash = repair::optional_hash(&headers, "x-keeps-source-sha256")?;
    let id = uuid(&id)?;
    let file_id = uuid(&file_id)?;
    let jobs = state.jobs.clone();
    let lib = library.clone();
    let batch_id = id.clone();
    let fid = file_id.clone();
    let (batch, file, destination) = tokio::task::spawn_blocking(move || -> Result<_> {
        let batch = load(&jobs.db.lock().unwrap(), &lib, &batch_id)?;
        let file = batch
            .files
            .iter()
            .find(|f| f.input.id == fid)
            .cloned()
            .ok_or_else(|| invalid("file not found"))?;
        let destination = target(&jobs, &lib, &batch.target_path)?;
        Ok((batch, file, destination))
    })
    .await
    .map_err(anyhow::Error::from)??;
    if file.uploaded {
        if source_hash
            .as_ref()
            .is_some_and(|hash| file.received_sha256.as_ref() != Some(hash))
        {
            return Err(conflict("uploaded source checksum differs; repair required").into());
        }
        return Ok(Json(json!({"uploaded":true})));
    }
    let temporary = tempfile::Builder::new()
        .prefix(".keeps-import-")
        .tempfile_in(&destination)
        .map_err(anyhow::Error::from)?;
    let mut writer = tokio::fs::File::from_std(temporary.reopen().map_err(anyhow::Error::from)?);
    let mut size = 0u64;
    let mut hash = Sha256::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(anyhow::Error::from)?;
        if let Ok(bytes) = frame.into_data() {
            size += bytes.len() as u64;
            ensure_upload_size(size, file.input.size)?;
            writer
                .write_all(&bytes)
                .await
                .map_err(anyhow::Error::from)?;
            hash.update(&bytes);
        }
    }
    let received_sha256 = crate::media::hex(hash.finalize());
    if size != file.input.size
        || source_hash
            .as_ref()
            .is_some_and(|expected| expected != &received_sha256)
        || file
            .received_sha256
            .as_ref()
            .or(file.input.sha256.as_ref())
            .is_some_and(|expected| expected != &received_sha256)
    {
        return Err(invalid("uploaded size or SHA256 does not match manifest").into());
    }
    writer.sync_all().await.map_err(anyhow::Error::from)?;
    drop(writer);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let _import = state.jobs.import_mutation.lock().unwrap();
        let destination = target(&state.jobs, &library, &batch.target_path)?;
        let db = state.jobs.db.lock().unwrap();
        let mut current = load(&db, &library, &id)?;
        let current_id = current.id.clone();
        let item = current
            .files
            .iter_mut()
            .find(|f| f.input.id == file_id)
            .context("import file disappeared")?;
        if item.uploaded {
            return Ok(());
        }
        let output = staging(&destination, &current_id, &item.input.id);
        match std::fs::hard_link(temporary.path(), &output) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&output)?;
                ensure!(
                    metadata.is_file()
                        && !metadata.file_type().is_symlink()
                        && metadata.len() == item.input.size
                        && item
                            .received_sha256
                            .as_ref()
                            .is_none_or(|digest| digest == &received_sha256)
                        && crate::media::sha256_file(&output)?
                            == item.received_sha256.as_deref().unwrap_or(&received_sha256),
                    conflict("destination appeared after prepare; existing file was preserved")
                );
            }
            Err(e) => return Err(e).context("publish imported original without overwriting"),
        }
        std::fs::File::open(&destination)?.sync_all()?;
        drop(temporary);
        item.digest_stamp = Some(DigestStamp::read(&output)?);
        item.received_sha256 = Some(received_sha256);
        item.identity_pending = true;
        item.uploaded = true;
        save(&db, &library, &current)?;
        Ok(())
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(Json(json!({"uploaded":true})))
}
fn ensure_upload_size(size: u64, expected: u64) -> Result<(), ApiError> {
    if size > expected {
        Err(invalid("upload exceeds declared size").into())
    } else {
        Ok(())
    }
}
#[derive(Default, Deserialize)]
struct FinishQuery {
    #[serde(default, rename = "async")]
    asynchronous: bool,
}

fn publication_status(jobs: &Jobs, batch: &Batch) -> Result<Value> {
    let status = if batch.finished {
        "finished"
    } else if batch.finish_requested && batch.finish_error.is_some() {
        "failed"
    } else if batch.finish_requested {
        "publishing"
    } else {
        "uploading"
    };
    let job = batch
        .job_id
        .as_deref()
        .map(|id| jobs.job(id))
        .transpose()?
        .flatten();
    Ok(json!({"id": batch.id, "status": status,
        "completedFiles": batch.files.iter().filter(|file| file.published).count(),
        "totalFiles": batch.files.len(), "error": batch.finish_error, "job": job}))
}

fn pipeline_status(state: &AppState, library: &str, id: &str) -> Result<Value> {
    let batch = load(&state.jobs.db.lock().unwrap(), library, id)?;
    let mut response = publication_status(&state.jobs, &batch)?;
    response["plannedFiles"] = json!(
        batch
            .files
            .iter()
            .filter(|f| !planning::needs_plan(&batch, f))
            .count()
    );
    if batch.files.iter().any(|file| file.repair.is_some()) {
        if batch.finish_error.is_none() {
            response["status"] = json!("repairing");
        }
        return Ok(response);
    }
    if !batch.finished {
        let groups = batch
            .files
            .iter()
            .filter(|f| f.duplicate_path.is_none())
            .map(|f| group(&f.input).map(|g| g.0))
            .collect::<Result<HashSet<_>>>()?;
        response["indexTotal"] = json!(groups.len());
        response["thumbnailTotal"] = json!(groups.len());
        response["indexedFiles"] = json!(0);
        response["thumbnailCompleted"] = json!(0);
        return Ok(response);
    }
    let db = state.store.read()?;
    let paths: HashSet<String> = batch
        .files
        .iter()
        .filter(|f| f.duplicate_path.is_none())
        .filter(|f| {
            FsPath::new(&f.file_name)
                .extension()
                .is_none_or(|e| !e.eq_ignore_ascii_case("xmp"))
        })
        .map(|f| {
            FsPath::new(&batch.target_path)
                .join(&f.file_name)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let mut photo_groups: BTreeMap<_, Vec<&String>> = BTreeMap::new();
    for path in &paths {
        let file = FsPath::new(path);
        photo_groups
            .entry((file.parent(), destination_stem(path)))
            .or_default()
            .push(path);
    }
    let mut ready_assets = HashSet::new();
    let mut media_error: Option<String> = None;
    let paths_json = serde_json::to_string(&paths)?;
    let indexed_assets = db.prepare("SELECT p.path,p.asset_id FROM json_each(?2) wanted CROSS JOIN catalog_paths p ON p.library_id=?1 AND p.path=wanted.value")?.query_map(params![library,paths_json],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<BTreeMap<_,_>>>()?;
    let indexed = indexed_assets.len();
    let assets: HashSet<_> = indexed_assets.values().collect();
    for asset in &assets {
        let media: Option<(String,Option<String>,bool)> = db.query_row("SELECT c.status,coalesce(CASE WHEN c.status='failed' THEN c.last_error END,CASE WHEN c.browse_attempts>=4 THEN c.browse_last_error END),coalesce(c.status='ready' AND c.spec=?3 AND c.source_hash=coalesce(d.content_hash,a.content_hash) AND c.thumbnail IS NOT NULL AND c.browse_thumbnail IS NOT NULL AND json_extract(c.browse_thumbnail,'$.sourceThumbnailVersion')=json_extract(c.thumbnail,'$.version') AND json_extract(c.browse_thumbnail,'$.spec')=?4,0) FROM media_cache c JOIN catalog_assets a ON a.library_id=c.library_id AND a.id=c.asset_id LEFT JOIN catalog_defaults d ON d.library_id=a.library_id AND d.asset_id=a.id WHERE c.library_id=?1 AND c.asset_id=?2",params![library,asset,crate::cache_pipeline::spec()?,crate::browse_cache::SPEC],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if let Some((status, error, complete)) = media {
            if complete {
                ready_assets.insert(*asset);
            }
            if status == "failed" || error.is_some() {
                media_error = error;
            }
        }
    }
    let expired: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM import_compute_leases WHERE library_id=?1 AND batch_id=?2 AND expires_at<=unixepoch())", params![library,batch.id], |r| r.get(0))?;
    if expired
        && (indexed < paths.len() || ready_assets.len() < assets.len())
        && media_error.is_none()
    {
        media_error = Some("客户端计算已中断或超时，请在客户端手动继续导入。".into());
    }
    drop(db);
    response["publicationComplete"] = json!(batch.finished);
    response["skippedFiles"] = json!(batch.files.iter().filter(|file| file.skipped).count());
    response["duplicatePaths"] = json!(
        batch
            .files
            .iter()
            .filter(|file| file.skipped && !file.file_name.to_ascii_lowercase().ends_with(".xmp"))
            .map(
                |file| file.duplicate_path.clone().unwrap_or_else(|| FsPath::new(
                    &batch.target_path
                )
                .join(&file.file_name)
                .to_string_lossy()
                .into_owned())
            )
            .collect::<std::collections::BTreeSet<_>>()
    );
    response["indexedFiles"] = json!(
        photo_groups
            .values()
            .filter(|group| group.iter().all(|path| indexed_assets.contains_key(*path)))
            .count()
    );
    response["indexTotal"] = json!(photo_groups.len());
    response["thumbnailTotal"] = json!(photo_groups.len());
    response["thumbnailCompleted"] = json!(
        photo_groups
            .values()
            .filter(|group| group.iter().all(|path| indexed_assets
                .get(*path)
                .is_some_and(|asset| ready_assets.contains(asset))))
            .count()
    );
    let mut job_ids: HashSet<_> = batch.group_jobs.values().cloned().collect();
    job_ids.extend(batch.job_id.clone());
    let jobs = job_ids
        .iter()
        .map(|id| state.jobs.job(id))
        .collect::<Result<Vec<_>>>()?;
    if let Some(job) = jobs
        .iter()
        .flatten()
        .find(|j| j.status == "failed" || j.status == "cancelled" || j.failed > 0)
    {
        response["status"] = json!("failed");
        response["error"] = json!(job.error.as_deref().unwrap_or("index task cancelled"));

        return Ok(response);
    }
    if let Some(error) = &media_error {
        response["status"] = json!("failed");
        response["error"] = json!(error);
        return Ok(response);
    }
    if batch.finished {
        if indexed < paths.len()
            || jobs
                .iter()
                .any(|j| j.as_ref().is_none_or(|j| j.status != "completed"))
        {
            response["status"] = json!("indexing");
        } else if let Some(error) = media_error {
            response["status"] = json!("failed");
            response["error"] = json!(error);
        } else if ready_assets.len() < assets.len() {
            response["status"] = json!("thumbnails");
        } else {
            response["status"] = json!("finished");
        }
    }
    Ok(response)
}
async fn finish_status(
    State(state): State<Arc<AppState>>,
    Path((library, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        tokio::task::spawn_blocking(move || pipeline_status(&state, &library, &id))
            .await
            .map_err(anyhow::Error::from)??,
    ))
}

async fn finish(
    State(state): State<Arc<AppState>>,
    Path((library, id)): Path<(String, String)>,
    Query(query): Query<FinishQuery>,
) -> Result<Json<Value>, ApiError> {
    let submit_state = state.clone();
    let lib = library.clone();
    let batch_id = id.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let jobs = &submit_state.jobs;
        let _guard = jobs.import_mutation.lock().unwrap();
        let mut batch = load(&jobs.db.lock().unwrap(), &lib, &batch_id)?;
        ensure!(
            batch.files.iter().all(|file| file.uploaded),
            conflict("upload all files before finishing import")
        );
        if batch.finish_error.is_some() || !batch.group_jobs.is_empty() {
            resume_pipeline(&submit_state, &lib, &batch_id)?;
            batch = load(&jobs.db.lock().unwrap(), &lib, &batch_id)?;
        }
        if !batch.finished && !batch.finish_requested {
            batch.finish_requested = true;
            save(&jobs.db.lock().unwrap(), &lib, &batch)?;
        }
        Ok(())
    })
    .await
    .map_err(anyhow::Error::from)??;
    if query.asynchronous {
        return finish_status(State(state), Path((library, id))).await;
    }
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            let _guard = state.jobs.import_mutation.lock().unwrap();
            execute_finish(&state.jobs, &state.store, &library, &id, None)
        })
        .await
        .map_err(anyhow::Error::from)??,
    ))
}

pub fn interrupt_pending(jobs: &Jobs) -> Result<()> {
    jobs.db.lock().unwrap().execute("UPDATE imports SET manifest=json_set(manifest,'$.finishError','服务已重启，导入已中断；请在客户端手动继续导入。') WHERE json_extract(manifest,'$.finished')=0 AND json_extract(manifest,'$.finishRequested')=1 AND json_extract(manifest,'$.finishError') IS NULL AND NOT EXISTS(SELECT 1 FROM json_each(manifest,'$.files') WHERE json_extract(value,'$.repair') IS NOT NULL)", [])?;
    Ok(())
}

pub fn run(
    jobs: Arc<Jobs>,
    store: Arc<crate::store::Store>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> Result<()> {
    use std::sync::atomic::Ordering;
    while !stop.load(Ordering::Relaxed) {
        let pending = {
            let db = jobs.db.lock().unwrap();
            let mut query = db.prepare("SELECT library_id,id FROM imports WHERE json_extract(manifest,'$.finished')=0 AND (json_extract(manifest,'$.finishRequested')=1 OR EXISTS(SELECT 1 FROM json_each(manifest,'$.files') WHERE json_extract(value,'$.repair') IS NOT NULL)) AND json_extract(manifest,'$.finishError') IS NULL")?;
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let idle = pending.is_empty();
        for (library, id) in pending {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let _guard = jobs.import_mutation.lock().unwrap();
            let current = load(&jobs.db.lock().unwrap(), &library, &id)?;
            if current.finished || current.finish_error.is_some() {
                continue;
            }
            let result = repair::execute(&jobs, &store, &library, &id)
                .and_then(|_| execute_finish(&jobs, &store, &library, &id, Some(&stop)));
            if let Err(error) = result {
                let db = jobs.db.lock().unwrap();
                let mut failed = load(&db, &library, &id)?;
                failed.finish_error = Some(format!("{error:#}"));
                save(&db, &library, &failed)?;
                tracing::error!(batch = %id, error = %format!("{error:#}"), "Import publishing failed");
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(if idle {
            5000
        } else {
            250
        }));
    }
    Ok(())
}

fn execute_finish(
    jobs: &Jobs,
    store: &crate::store::Store,
    library: &str,
    id: &str,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Value> {
    let result = finish_batch(jobs, store, library, id, stop);
    if let Err(error) = &result {
        let db = jobs.db.lock().unwrap();
        let mut batch = load(&db, library, id)?;
        batch.finish_error = Some(format!("{error:#}"));
        save(&db, library, &batch).with_context(|| format!("persist import failure: {error:#}"))?;
    }
    result
}

fn publish_checkpoint(
    jobs: &Jobs,
    library: &str,
    batch: &Batch,
    staged: &mut Vec<(std::path::PathBuf, std::path::PathBuf)>,
) -> Result<()> {
    if staged.is_empty() {
        return Ok(());
    }
    // Persist directory entries before recording publication, amortizing each
    // directory flush across the checkpoint rather than flushing every file.
    let parents: HashSet<_> = staged.iter().map(|(_, parent)| parent).collect();
    for parent in parents {
        std::fs::File::open(parent)?.sync_all()?;
    }
    let db = jobs.db.lock().unwrap();
    let mut latest = load(&db, library, &batch.id)?;
    for file in &mut latest.files {
        if batch
            .files
            .iter()
            .any(|saved| saved.input.id == file.input.id && saved.published)
        {
            let saved = batch
                .files
                .iter()
                .find(|saved| saved.input.id == file.input.id)
                .unwrap();
            file.published = true;
            file.digest_stamp = saved.digest_stamp.clone();
        }
    }
    save(&db, library, &latest)?;
    drop(db);
    // Retain the staging inode until the publication checkpoint is durable, so a
    // restart can distinguish our own hard link from an unrelated late collision.
    let mut files = Vec::new();
    for (path, _) in staged.iter() {
        let file = latest
            .files
            .iter()
            .find(|file| {
                staging(FsPath::new(&latest.target_path), &latest.id, &file.input.id) == *path
            })
            .context("publication file missing")?;
        files.push(file);
    }
    finalize_publications(jobs, library, &latest, &files)?;
    staged.clear();
    Ok(())
}

fn sync_staging_directory(root: &FsPath) -> Result<()> {
    std::fs::File::open(root)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("同步导入暂存目录 {}", root.display()))
}

fn finalize_publications(jobs: &Jobs, library: &str, batch: &Batch, files: &[&File]) -> Result<()> {
    let mut receipts = Vec::new();
    for file in files {
        let destination = FsPath::new(&batch.target_path).join(&file.file_name);
        let staged = staging(FsPath::new(&batch.target_path), &batch.id, &file.input.id);
        let unchanged = file.publication_pending
            && file.digest_stamp.as_ref() == Some(&DigestStamp::read(&destination)?);
        if staged.try_exists()? {
            std::fs::remove_file(staged).context("remove completed import staging link")?;
        }
        receipts.push((
            file,
            destination.clone(),
            unchanged,
            DigestStamp::read(&destination)?,
        ));
    }
    sync_staging_directory(FsPath::new(&batch.target_path))?;
    let mut db = jobs.db.lock().unwrap();
    let tx = db.transaction()?;
    let mut latest = load(&tx, library, &batch.id)?;
    for (file, destination, unchanged, stamp) in receipts {
        if let Some(hash) = &file.received_sha256 {
            if unchanged {
                save_digest(&tx, library, &destination, hash, &stamp)?;
            }
            Jobs::permit_file(&tx, library, &destination, hash, Some(&batch.id))?;
        }
        latest
            .files
            .iter_mut()
            .find(|entry| entry.input.id == file.input.id)
            .context("import file missing")?
            .publication_pending = false;
    }
    save(&tx, library, &latest)?;
    tx.commit()?;
    Ok(())
}

fn require_import_directory(
    db: &rusqlite::Connection,
    library: &str,
    asset: &str,
    target: &FsPath,
    file: &File,
) -> Result<()> {
    if file
        .unverified_duplicate_assets
        .iter()
        .any(|id| id == asset)
    {
        return Ok(());
    }
    let canonical: Option<String> = db
        .query_row(
            "SELECT directory FROM catalog_asset_directories WHERE library_id=? AND asset_id=?",
            params![library, asset],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(directory) = canonical {
        ensure!(
            target == FsPath::new(&directory),
            conflict(format!("照片已归属其他目录：{directory}"))
        );
    }
    Ok(())
}

fn import_file_identity<'a>(
    file: &File,
    path: &FsPath,
    sidecar_at: impl Fn(&FsPath) -> Option<&'a File>,
) -> Value {
    let mut tags = file.source_identity_tags.clone();
    for candidate in crate::media::sidecar_candidates(path) {
        let Some(sidecar) = sidecar_at(&candidate) else {
            continue;
        };
        for (key, value) in &sidecar.source_identity_tags {
            tags.entry(key.clone()).or_insert_with(|| value.clone());
        }
        if candidate == crate::identity::sidecar_path(path)
            && let Some(id) =
                crate::media::source_identity(&Value::Object(sidecar.source_identity_tags.clone()))
                    ["photoID"]
                    .as_str()
        {
            tags.insert(
                "XMP:Identifier".into(),
                json!(format!("https://keeps.photos/photo/{id}")),
            );
        }
    }
    crate::media::source_identity(&Value::Object(tags))
}

fn verify_group_locations(
    jobs: &Jobs,
    store: &crate::store::Store,
    library: &str,
    batch: &Batch,
    groups: &BTreeMap<String, Vec<usize>>,
    eligible: &HashSet<usize>,
) -> Result<()> {
    let catalog = store.read()?;
    let mut db = jobs.db.lock().unwrap();
    let tx = db.transaction()?;
    for indices in groups
        .values()
        .filter(|indices| indices.iter().all(|i| eligible.contains(i)))
    {
        let files = indices.iter().map(|index| &batch.files[*index]);
        let Some(anchor) = files
            .clone()
            .find(|file| !file.skipped && !file.file_name.to_ascii_lowercase().ends_with(".xmp"))
            .or_else(|| files.clone().find(|file| !file.skipped))
        else {
            continue;
        };
        let group = group(&anchor.input)?.0;
        let declared = anchor.matched_photo_id.as_deref();
        let folder = FsPath::new(&batch.target_path).join(&anchor.file_name);
        let target = folder.parent().context("import parent")?;
        let mut roots = HashSet::new();
        let mut claims = Vec::new();
        if let Some(id) = declared {
            roots.insert(id.to_owned());
            claims.push(("photo_id", id.to_owned(), anchor));
            if let Some(asset) =
                crate::catalog::identified_photo(&catalog, library, &Value::Null, Some(id), None)?
            {
                require_import_directory(&catalog, library, &asset, target, anchor)?;
            }
        }
        let media = files
            .clone()
            .filter(|file| !file.skipped && !file.file_name.to_ascii_lowercase().ends_with(".xmp"));
        let sidecars = files
            .clone()
            .filter(|file| !file.skipped && file.file_name.to_ascii_lowercase().ends_with(".xmp"));
        let sidecar_only = media.clone().next().is_none();
        for file in media.chain(sidecars.clone().filter(|_| sidecar_only)) {
            let path = FsPath::new(&file.file_name);
            let identity = import_file_identity(file, path, |candidate| {
                sidecars
                    .clone()
                    .find(|sidecar| FsPath::new(&sidecar.file_name) == candidate)
            });
            let root = identity["photoID"].as_str();
            if let Some(id) = root {
                roots.insert(id.to_owned());
                claims.push(("photo_id", id.to_owned(), file));
            }
            for (kind, value) in crate::catalog::photo_source_keys(&identity) {
                if kind == "software" && crate::identity::normalize(&value).is_some() {
                    claims.push(("photo_id", value.clone(), file));
                }
                claims.push((kind, value, file));
            }
            if let Some(asset) =
                crate::catalog::identified_photo(&catalog, library, &identity, root, None)?
            {
                require_import_directory(&catalog, library, &asset, target, file)?;
            }
        }
        ensure!(
            roots.len() <= 1,
            conflict("同一导入组包含不同的照片身份，请先核对")
        );
        for (kind, value, file) in claims {
            reserve_import_match(&tx, library, batch, &group, kind, &value, file)?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn finish_batch(
    jobs: &Jobs,
    store: &Store,
    library: &str,
    id: &str,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Value> {
    let _directory_guard = jobs.directory_mutation.read().unwrap();
    crate::directory_move::ensure_reconciled(jobs)?;
    let batch = load(&jobs.db.lock().unwrap(), library, id)?;
    if batch.files.iter().any(|file| file.repair.is_some()) {
        return Ok(json!({"status":"repairing"}));
    }
    if !batch.finish_requested && !batch.finished {
        return Ok(json!({"status":"uploading"}));
    }
    if let Some(job_id) = batch.job_id {
        return Ok(json!({"job":jobs.job(&job_id)?}));
    }
    let destination = target(jobs, library, &batch.target_path)?;
    ensure!(
        batch.files.iter().all(|f| f.uploaded),
        conflict("upload all files before finishing import")
    );
    let mut batch = batch;
    planning::probe_staged_files(jobs, library, &destination, &mut batch)?;
    plan_batch(jobs, store, library, &destination, &mut batch)?;
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, file) in batch
        .files
        .iter()
        .enumerate()
        .filter(|(_, file)| file.duplicate_path.is_none())
    {
        let path = FsPath::new(&file.file_name);
        let key = format!(
            "{}/{}",
            path.parent().context("import parent")?.display(),
            destination_stem(&file.file_name)
        );
        groups.entry(key).or_default().push(index);
    }
    groups.retain(|key, indices| {
        !batch.group_jobs.contains_key(key)
            || indices
                .iter()
                .any(|&i| !batch.files[i].published || batch.files[i].publication_pending)
    });
    if batch.group_jobs.keys().any(|key| groups.contains_key(key)) {
        // The new publication checkpoint must survive a restart with the old index job invalidated.
        batch.group_jobs.retain(|key, _| !groups.contains_key(key));
        save(&jobs.db.lock().unwrap(), library, &batch)?;
    }
    let eligible: HashSet<usize> = groups.values().flatten().copied().collect();
    verify_group_locations(jobs, store, library, &batch, &groups, &eligible)?;
    let folder = jobs
        .folders()?
        .into_iter()
        .find(|f| f.active && f.library_id == library && destination.starts_with(&f.path))
        .context("tracked import folder disappeared")?;
    for (_, item) in batch
        .files
        .iter()
        .enumerate()
        .filter(|(i, _)| eligible.contains(i))
    {
        import_directory(
            &destination,
            FsPath::new(&item.file_name)
                .parent()
                .context("import parent")?,
            false,
        )?;
    }
    for item in batch
        .files
        .iter()
        .enumerate()
        .filter(|(i, item)| eligible.contains(i) && item.skipped)
        .map(|(_, item)| item)
    {
        planning::verify_existing(jobs, library, &destination.join(&item.file_name), item)?;
    }
    planning::remove_skipped_staging(jobs, store, library, &batch, &destination)?;
    {
        let mut current = load(&jobs.db.lock().unwrap(), library, id)?;
        // Discover a late collision before exposing any sidecar from this batch.
        for item in current
            .files
            .iter()
            .enumerate()
            .filter(|(i, item)| eligible.contains(i) && !item.published)
            .map(|(_, item)| item)
        {
            let staged = staging(&destination, &current.id, &item.input.id);
            if let Some(hash) = &item.received_sha256
                && item.digest_stamp.as_ref() != Some(&DigestStamp::read(&staged)?)
            {
                ensure!(
                    file_digest(jobs, library, &staged)? == *hash,
                    conflict("已验证的导入文件发生变更，请重新上传")
                );
            }
            let output = destination.join(&item.file_name);
            match std::fs::symlink_metadata(&output) {
                Ok(_) => ensure!(
                    same_file(&staging(&destination, &current.id, &item.input.id), &output)?,
                    conflict("destination appeared after prepare; existing file was preserved")
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error).context("inspect import destination"),
            }
        }
        let mut order: Vec<usize> = eligible.iter().copied().collect();
        order.sort_by_key(|i| {
            !current.files[*i]
                .file_name
                .to_ascii_lowercase()
                .ends_with(".xmp")
        });
        // Sidecars must exist before any original becomes visible to the scanner.
        let mut checkpoint = Vec::new();
        for index in order {
            if stop.is_some_and(|stop| stop.load(std::sync::atomic::Ordering::Relaxed)) {
                publish_checkpoint(jobs, library, &current, &mut checkpoint)?;
                return Ok(json!({"status": "publishing"}));
            }
            if current.files[index].published {
                if current.files[index].publication_pending {
                    finalize_publications(jobs, library, &current, &[&current.files[index]])?;
                }
                continue;
            }
            let item = &current.files[index];
            let staged = staging(&destination, &current.id, &item.input.id);
            let parent = import_directory(
                &destination,
                FsPath::new(&item.file_name)
                    .parent()
                    .context("import parent")?,
                true,
            )?;
            let output = destination.join(&item.file_name);
            let verified = match &item.digest_stamp {
                Some(stamp) => DigestStamp::read(&staged)? == *stamp,
                None => false,
            };
            match std::fs::hard_link(&staged, &output) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    ensure!(
                        same_file(&staged, &output)?,
                        conflict("destination appeared after prepare; existing file was preserved")
                    );
                }
                Err(e) => {
                    return Err(e).context("publish imported original without overwriting");
                }
            }
            current.files[index].digest_stamp = if verified {
                Some(DigestStamp::read(&output)?)
            } else {
                None
            };
            current.files[index].published = true;
            checkpoint.push((staged, parent));
            if checkpoint.len() == 32 {
                publish_checkpoint(jobs, library, &current, &mut checkpoint)?;
            }
        }
        publish_checkpoint(jobs, library, &current, &mut checkpoint)?;
    }
    for (key, indices) in groups {
        let original = indices
            .iter()
            .map(|i| &batch.files[*i])
            .find(|f| !f.file_name.to_ascii_lowercase().ends_with(".xmp"))
            .or_else(|| indices.first().map(|i| &batch.files[*i]));
        if let Some(original) = original {
            let job =
                jobs.enqueue_manual_file(&folder.id, &destination.join(&original.file_name))?;
            let db = jobs.db.lock().unwrap();
            let mut current = load(&db, library, id)?;
            current.group_jobs.insert(key, job.id);
            save(&db, library, &current)?;
        }
    }
    let db = jobs.db.lock().unwrap();
    let mut batch = load(&db, library, id)?;
    if batch.finish_requested && batch.files.iter().all(|f| f.published) {
        batch.finished = true;
        batch.job_id = batch.group_jobs.values().next_back().cloned();
        save(&db, library, &batch)?;
    }
    let job_id = batch.job_id.clone();
    drop(db);
    Ok(
        json!({"status": if batch.finished { "finished" } else { "uploading" }, "job":job_id.map(|id|jobs.job(&id)).transpose()?.flatten()}),
    )
}

fn staging(destination: &FsPath, batch: &str, file: &str) -> std::path::PathBuf {
    destination.join(format!(".keeps-import-{batch}-{file}"))
}

pub(crate) fn group_pending_publication(
    jobs: &Jobs,
    library: &str,
    paths: &[std::path::PathBuf],
) -> Result<bool> {
    let manifests = {
        let db = jobs.db.lock().unwrap();
        let mut query = db.prepare("SELECT manifest FROM imports WHERE library_id=? AND json_extract(manifest,'$.finished')=0")?;
        query
            .query_map([library], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let groups: HashSet<_> = paths
        .iter()
        .filter_map(|path| {
            Some((
                path.parent()?.to_owned(),
                destination_stem(path.file_name()?.to_str()?),
            ))
        })
        .collect();
    for manifest in manifests {
        let batch: Batch =
            serde_json::from_str(&manifest).context("read pending import manifest")?;
        for file in batch
            .files
            .iter()
            .filter(|file| !file.awaiting_plan && (!file.published || file.publication_pending))
        {
            let path = FsPath::new(&batch.target_path).join(&file.file_name);
            if groups.contains(&(
                path.parent().context("import parent")?.to_owned(),
                destination_stem(&file.file_name),
            )) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn destination_stem(name: &str) -> String {
    let path = FsPath::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xmp"))
        && (crate::media::is_photo(FsPath::new(stem)) || crate::media::is_video(FsPath::new(stem)))
    {
        FsPath::new(stem)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(stem)
            .to_lowercase()
    } else {
        stem.to_lowercase()
    }
}

fn same_file(first: &FsPath, second: &FsPath) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let a = std::fs::symlink_metadata(first)?;
    let b = std::fs::symlink_metadata(second)?;
    Ok(a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(jobs: &Jobs, library: &str, id: &str) -> Result<Value> {
        let batch = load(&jobs.db.lock().unwrap(), library, id)?;
        publication_status(jobs, &batch)
    }

    fn fixture_catalog(jobs: &Jobs) -> Store {
        let db = jobs.db.lock().unwrap();
        let path = FsPath::new(db.path().unwrap()).with_file_name("catalog.sqlite");
        Store::open(&path, true).unwrap()
    }

    fn fixture_original(store: &Store, path: &FsPath) -> String {
        let bytes = std::fs::read(path).unwrap();
        let digest = crate::media::hex(Sha256::digest(&bytes));
        let name = path.file_name().unwrap().to_str().unwrap();
        let role = if crate::media::is_raw(path) {
            "raw_original"
        } else {
            "jpeg_original"
        };
        store.ingest_original(
            "lib", path.to_str().unwrap(),
            &json!({"contentHash":digest,"sizeBytes":bytes.len(),"role":role}),
            &json!({"originalFilename":name,"contentFingerprint":digest,"metadataFingerprint":"test","rating":0,"flagState":"unflagged","tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"}),
        ).unwrap();
        store
            .read()
            .unwrap()
            .query_row(
                "SELECT asset_id FROM catalog_physical_files WHERE library_id='lib' AND path=?",
                [path.to_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn structure_input(root: &FsPath, paths: &[&str], deduplicate: bool) -> Prepare {
        Prepare {
            id: uuid::Uuid::new_v4().to_string(),
            target_path: root.to_string_lossy().into_owned(),
            deduplicate,
            preserve_structure: true,
            files: paths
                .iter()
                .map(|path| InputFile {
                    id: uuid::Uuid::new_v4().to_string(),
                    relative_path: (*path).into(),
                    size: 8,
                    sha256: Some(crate::media::hex(Sha256::digest(b"original"))),
                })
                .collect(),
        }
    }

    fn stage_fixture(batch: &mut Batch, index: usize, bytes: &[u8]) -> Result<()> {
        let file = &mut batch.files[index];
        assert_eq!(file.input.size, bytes.len() as u64);
        let path = staging(FsPath::new(&batch.target_path), &batch.id, &file.input.id);
        std::fs::write(&path, bytes)?;
        file.received_sha256 = Some(crate::media::sha256_file(&path)?);
        file.digest_stamp = Some(DigestStamp::read(&path)?);
        file.uploaded = true;
        Ok(())
    }

    fn finish_fixture(jobs: &Jobs, store: &Store, batch: &mut Batch) -> Result<Batch> {
        batch.finish_requested = true;
        save(&jobs.db.lock().unwrap(), "lib", batch)?;
        execute_finish(jobs, store, "lib", &batch.id, None)?;
        load(&jobs.db.lock().unwrap(), "lib", &batch.id)
    }

    fn stage_and_finish(jobs: &Jobs, mut batch: Batch, contents: &[&[u8]]) -> Result<Batch> {
        assert_eq!(batch.files.len(), contents.len());
        for (index, bytes) in contents.iter().enumerate() {
            stage_fixture(&mut batch, index, bytes)?;
        }
        finish_fixture(jobs, &fixture_catalog(jobs), &mut batch)
    }

    fn fixture_state(root: &FsPath) -> Result<Arc<AppState>> {
        let photos = root.join("photos");
        std::fs::create_dir(&photos)?;
        let keeps = root.join("keeps");
        let state = Arc::new(AppState {
            previews: Arc::new(crate::previews::PreviewStorage::new(
                &keeps,
                Some(&photos),
                "http://localhost",
                "test",
            )?),
            store: Arc::new(Store::open(&keeps.join("db/catalog.sqlite"), true)?),
            jobs: Arc::new(Jobs::open(&keeps.join("db/jobs.sqlite"), &photos)?),
            access_token: String::new(),
            library_id: "lib".into(),
            original_root_names: Default::default(),
        });
        state.jobs.add_folder("lib", ".")?;
        Ok(state)
    }

    fn xmp_with_id(id: uuid::Uuid) -> String {
        format!(
            r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:xmp="http://ns.adobe.com/xap/1.0/"><rdf:Description rdf:about=""><xmp:Identifier><rdf:Bag><rdf:li>https://keeps.photos/photo/{id}</rdf:li></rdf:Bag></xmp:Identifier></rdf:Description></rdf:RDF>"#
        )
    }

    #[tokio::test]
    async fn staged_xmp_identity_conflict_in_group_33_leaves_no_claims_or_name_reservations()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let mut contents: BTreeMap<String, String> = (0..32)
            .map(|n| (format!("card/{n:02}.jpg"), format!("source{n:02}")))
            .collect();
        contents.insert("card/img.jpg".into(), "original".into());
        contents.insert("card/img.xmp".into(), xmp_with_id(uuid::Uuid::new_v4()));
        contents.insert("card/img.jpg.xmp".into(), xmp_with_id(uuid::Uuid::new_v4()));
        let paths = contents.keys().map(String::as_str).collect::<Vec<_>>();
        let mut input = structure_input(state.jobs.root(), &paths, true);
        for file in &mut input.files {
            file.size = contents[&file.relative_path].len() as u64;
            file.sha256 = None;
        }
        let batch = prepare(&state.jobs, "lib", input)?;
        for file in &batch.files {
            let data = contents.remove(&file.input.relative_path).unwrap();
            assert!(
                upload(
                    State(state.clone()),
                    Path(("lib".into(), batch.id.clone(), file.input.id.clone())),
                    axum::http::HeaderMap::new(),
                    Body::from(data),
                )
                .await
                .is_ok()
            );
        }
        assert!(
            finish(
                State(state.clone()),
                Path(("lib".into(), batch.id.clone())),
                Query(FinishQuery {
                    asynchronous: false
                })
            )
            .await
            .is_err()
        );
        let failed = pipeline_status(&state, "lib", &batch.id)?;
        assert_eq!(failed["status"], "failed");
        let message = failed["error"].as_str().unwrap();
        assert!(
            message.contains("这组照片的 XMP 含有不同的照片身份"),
            "{message}"
        );
        assert!(message.contains("card/img"), "{message}");
        assert!(!state.jobs.root().join("card").exists());
        assert!(state.jobs.jobs(10)?.is_empty());
        let db = state.jobs.db.lock().unwrap();
        let count: i64 = db.query_row(
            "SELECT count(*) FROM import_match_claims WHERE batch_id=?",
            [&batch.id],
            |r| r.get(0),
        )?;
        assert_eq!(count, 0);
        let saved = load(&db, "lib", &batch.id)?;
        assert!(saved.files.iter().all(|f| f.awaiting_plan
            && !f.matched
            && !f.published
            && f.file_name == f.input.relative_path));
        Ok(())
    }

    #[test]
    fn active_match_claim_persists_across_batches_and_resolves_after_indexing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let originals = dir.path().join("photos");
        std::fs::create_dir(&originals)?;
        let jobs_path = dir.path().join("jobs.sqlite");
        let jobs = Jobs::open(&jobs_path, &originals)?;
        let store = fixture_catalog(&jobs);
        jobs.add_folder("lib", ".")?;
        let identity = uuid::Uuid::new_v4();
        let sidecar = xmp_with_id(identity);
        let make_batch = |name: &str, bytes: &[u8], photo_id: uuid::Uuid| -> Result<Batch> {
            let sidecar = xmp_with_id(photo_id);
            let mut input = structure_input(
                jobs.root(),
                &[
                    &format!("{name}/photo.jpg"),
                    &format!("{name}/photo.jpg.xmp"),
                ],
                true,
            );
            input.files[0].sha256 = None;
            input.files[1].size = sidecar.len() as u64;
            input.files[1].sha256 = None;
            let mut batch = prepare(&jobs, "lib", input)?;
            stage_fixture(&mut batch, 0, bytes)?;
            stage_fixture(&mut batch, 1, sidecar.as_bytes())?;
            batch.files[1].source_identity_tags.insert(
                "XMP:Identifier".into(),
                json!([format!("https://keeps.photos/photo/{photo_id}")]),
            );
            Ok(batch)
        };
        let mut first = make_batch("first", b"original", identity)?;
        let mut second = make_batch("second", b"original", uuid::Uuid::new_v4())?;
        let mut third = make_batch("third", b"distinct", identity)?;
        finish_fixture(&jobs, &store, &mut first)?;
        drop(jobs);
        let jobs = Jobs::open(&jobs_path, &originals)?;
        for batch in [&mut second, &mut third] {
            let err = finish_fixture(&jobs, &store, batch).unwrap_err();
            assert!(format!("{err:#}").contains("正在处理同一张照片"), "{err:#}");
        }
        let first_path = jobs.root().join("first/photo.jpg");
        let text = first_path.to_str().unwrap();
        let hash = crate::media::sha256_file(&first_path)?;
        store.ingest_original("lib", text,
            &json!({"contentHash":hash,"sizeBytes":8,"role":"jpeg_original"}),
            &json!({"photoID":identity,"originalFilename":"photo.jpg","contentFingerprint":hash,"metadataFingerprint":"test","rating":0,"flagState":"unflagged","tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"}))?;
        jobs.complete_file_publication("lib", text, &hash)?;
        let reused = finish_fixture(&jobs, &store, &mut second)?;
        assert!(
            reused
                .files
                .iter()
                .all(|file| file.skipped && file.duplicate_path.as_deref() == Some(text))
        );
        assert!(
            reused
                .files
                .iter()
                .all(|file| !staging(jobs.root(), &second.id, &file.input.id).exists())
        );
        let retained = finish_fixture(&jobs, &store, &mut third)?;
        assert!(
            retained
                .files
                .iter()
                .all(|file| file.published && !file.skipped && file.duplicate_path.is_none())
        );
        assert_eq!(
            std::fs::read(jobs.root().join("third/photo.jpg"))?,
            b"distinct"
        );
        assert_eq!(
            std::fs::read(jobs.root().join("third/photo.jpg.xmp"))?,
            sidecar.as_bytes()
        );
        assert_eq!(std::fs::read(&first_path)?, b"original");
        assert_eq!(
            std::fs::read(first_path.with_extension("jpg.xmp"))?,
            sidecar.as_bytes()
        );
        Ok(())
    }

    #[test]
    fn identical_groups_in_one_batch_publish_distinct_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let mut input = structure_input(state.jobs.root(), &["A/photo.CR3", "B/photo.CR3"], true);
        input.preserve_structure = false;
        let mut batch = prepare(&state.jobs, "lib", input)?;
        for i in 0..2 {
            stage_fixture(&mut batch, i, b"original")?;
        }
        let done = finish_fixture(&state.jobs, &state.store, &mut batch)?;
        assert!(
            done.finished
                && done
                    .files
                    .iter()
                    .all(|file| file.published && !file.skipped && file.duplicate_path.is_none())
        );
        assert_eq!(done.group_jobs.len(), 2);
        for name in ["photo.CR3", "photo (1).CR3"] {
            assert_eq!(std::fs::read(state.jobs.root().join(name))?, b"original");
        }
        Ok(())
    }

    #[test]
    fn foreign_claim_is_reported_before_duplicate_file_is_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let jobs = &state.jobs;
        let path = jobs.root().join("existing.CR3");
        std::fs::write(&path, b"original")?;
        fixture_original(&state.store, &path);
        let make = |name| prepare(jobs, "lib", structure_input(jobs.root(), &[name], true));
        let mut owner = make("existing.CR3")?;
        stage_fixture(&mut owner, 0, b"original")?;
        let file = &owner.files[0];
        let hash = file.received_sha256.as_deref().unwrap();
        reserve_import_match(
            &jobs.db.lock().unwrap(),
            "lib",
            &owner,
            "existing",
            "sha256",
            hash,
            file,
        )?;
        let mut batch = make("other/incoming.CR3")?;
        stage_fixture(&mut batch, 0, b"original")?;
        let error = finish_fixture(jobs, &state.store, &mut batch).unwrap_err();
        assert!(format!("{error:#}").contains("正在处理同一张照片"));
        let cached = || -> Result<bool> {
            Ok(jobs.db.lock().unwrap().query_row(
                "SELECT EXISTS(SELECT 1 FROM import_file_digests WHERE path=?)",
                [path.to_str().unwrap()],
                |r| r.get(0),
            )?)
        };
        assert!(!cached()?);
        jobs.complete_file_publication("lib", path.to_str().unwrap(), hash)?;
        let done = finish_fixture(jobs, &state.store, &mut batch)?;
        assert!(done.files[0].skipped && cached()?);
        Ok(())
    }

    #[test]
    fn skipped_cleanup_requires_directory_sync_even_when_links_are_gone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let root = state.jobs.root().join("target");
        std::fs::create_dir(&root)?;
        let mut batch = prepare(
            &state.jobs,
            "lib",
            structure_input(&root, &["one.CR3"], true),
        )?;
        stage_fixture(&mut batch, 0, b"original")?;
        batch.files[0].skipped = true;
        let staged = staging(&root, &batch.id, &batch.files[0].input.id);
        std::fs::remove_file(staged)?;
        std::fs::remove_dir(&root)?;
        let error =
            planning::remove_skipped_staging(&state.jobs, &state.store, "lib", &batch, &root)
                .unwrap_err();
        assert!(format!("{error:#}").contains("同步导入暂存目录"));
        Ok(())
    }

    #[test]
    fn video_formats_keep_sidecars_together_on_collision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path())?;
        jobs.add_folder("lib", ".")?;
        for ext in ["MP4", "mov", "m4v", "avi", "mkv", "mts", "m2ts"] {
            let name = format!("clip.{ext}");
            let sidecar = format!("{name}.xmp");
            let batch = prepare(
                &jobs,
                "lib",
                structure_input(jobs.root(), &[&name, &sidecar, "clip.xmp"], false),
            )?;
            let batch = stage_and_finish(&jobs, batch, &[b"original".as_slice(); 3])?;
            assert_eq!(batch.files.len(), 3);
            let stems: HashSet<_> = batch
                .files
                .iter()
                .map(|f| destination_stem(&f.file_name))
                .collect();
            assert_eq!(stems.len(), 1);
            assert!(
                batch
                    .files
                    .iter()
                    .all(|f| jobs.root().join(&f.file_name).is_file())
            );
            assert_eq!(
                group(&batch.files[0].input)?.0,
                group(&batch.files[1].input)?.0
            );
        }
        assert!(
            prepare(
                &jobs,
                "lib",
                structure_input(jobs.root(), &["orphan.mp4.xmp"], false)
            )
            .is_err()
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn mp4_upload_finishes_with_nas_previews_and_unchanged_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let originals = dir.path().join("photos");
        std::fs::create_dir(&originals)?;
        let source = dir.path().join("source.mp4");
        let generated = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=96x64:d=0.2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&source)
            .status()?;
        ensure!(generated.success(), "generate test MP4");
        let bytes = std::fs::read(&source)?;
        let keeps = dir.path().join("keeps");
        let state = Arc::new(AppState {
            previews: Arc::new(crate::previews::PreviewStorage::new(
                &keeps,
                Some(&originals),
                "http://localhost",
                "test",
            )?),
            store: Arc::new(crate::store::Store::open(
                &keeps.join("db/control.sqlite"),
                true,
            )?),
            jobs: Arc::new(Jobs::open(&keeps.join("db/jobs.sqlite"), &originals)?),
            access_token: String::new(),
            library_id: "lib".into(),
            original_root_names: Default::default(),
        });
        state.jobs.add_folder("lib", ".")?;
        let mut input = structure_input(state.jobs.root(), &["clip.MP4"], false);
        input.files[0].size = bytes.len() as u64;
        input.files[0].sha256 = Some(crate::media::hex(Sha256::digest(&bytes)));
        let batch = prepare(&state.jobs, "lib", input)?;
        reserve_compute(&state.store, "lib", &batch, Some("mac"))?;
        let leases: i64 = state.store.lock()?.query_row(
            "SELECT count(*) FROM import_compute_leases",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(leases, 0);
        let _ = upload(
            State(state.clone()),
            Path((
                "lib".into(),
                batch.id.clone(),
                batch.files[0].input.id.clone(),
            )),
            axum::http::HeaderMap::new(),
            Body::from(bytes.clone()),
        )
        .await
        .ok()
        .context("upload test MP4")?;
        let _ = finish(
            State(state.clone()),
            Path(("lib".into(), batch.id.clone())),
            Query(FinishQuery {
                asynchronous: false,
            }),
        )
        .await
        .ok()
        .context("finish test MP4")?;
        let stop = std::sync::atomic::AtomicBool::new(false);
        while let Some(job) = state.jobs.claim_next()? {
            assert!(crate::worker::run_one(
                &state.store,
                &state.jobs,
                &state.previews,
                &job,
                &stop
            )?);
            state.store.finish_revision_batch(&job.id, false)?;
            state.jobs.finish(&job.id, None)?;
        }
        let asset: String = state.store.lock()?.query_row(
            "SELECT asset_id FROM catalog_paths WHERE path=?",
            [state.jobs.root().join("clip.MP4").to_str().unwrap()],
            |r| r.get(0),
        )?;
        crate::cache_pipeline::process_asset(
            &state.store,
            &state.jobs,
            &state.previews,
            "lib",
            &asset,
        )?;
        crate::browse_cache::process_asset(&state.store, &state.previews, "lib", &asset)?;
        let progress = pipeline_status(&state, "lib", &batch.id)?;
        assert_eq!(progress["status"], "finished", "{progress}");
        assert_eq!(progress["thumbnailCompleted"], 1);
        assert!(crate::identity::standard_sidecar_photo_id(&originals.join("clip.MP4"))?.is_some());
        assert_eq!(std::fs::read(&source)?, bytes);
        assert_eq!(std::fs::read(originals.join("clip.MP4"))?, bytes);
        Ok(())
    }

    #[test]
    fn startup_interrupts_requested_finish_and_keeps_uploads_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path()).unwrap();
        jobs.add_folder("lib", ".").unwrap();
        let batch = prepare(
            &jobs,
            "lib",
            structure_input(jobs.root(), &["image.CR3"], false),
        )
        .unwrap();
        interrupt_pending(&jobs).unwrap();
        assert_eq!(
            status(&jobs, "lib", &batch.id).unwrap()["status"],
            "uploading"
        );
        let mut batch = batch;
        stage_fixture(&mut batch, 0, b"original").unwrap();
        batch.finish_requested = true;
        save(&jobs.db.lock().unwrap(), "lib", &batch).unwrap();
        interrupt_pending(&jobs).unwrap();
        let interrupted = load(&jobs.db.lock().unwrap(), "lib", &batch.id).unwrap();
        assert!(interrupted.finish_error.unwrap().contains("手动"));
        assert!(!jobs.root().join("image.CR3").exists());
        assert_eq!(status(&jobs, "lib", &batch.id).unwrap()["status"], "failed");
    }

    #[test]
    fn digest_receipt_invalidates_same_size_edit_with_preserved_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path()).unwrap();
        let path = dir.path().join("image.CR3");
        std::fs::write(&path, b"original").unwrap();
        let original_time = std::fs::metadata(&path).unwrap().modified().unwrap();
        let first = file_digest(&jobs, "lib", &path).unwrap();
        assert_eq!(file_digest(&jobs, "lib", &path).unwrap(), first);
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&path, b"modified").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(original_time))
            .unwrap();
        let second = file_digest(&jobs, "lib", &path).unwrap();
        assert_ne!(first, second);
        assert_eq!(second, crate::media::sha256_file(&path).unwrap());
    }

    #[test]
    fn publication_preserves_verified_upload_digest_after_staging_unlink() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path()).unwrap();
        jobs.add_folder("lib", ".").unwrap();
        let mut batch = prepare(
            &jobs,
            "lib",
            structure_input(jobs.root(), &["image.CR3"], false),
        )
        .unwrap();
        let staged = staging(jobs.root(), &batch.id, &batch.files[0].input.id);
        stage_fixture(&mut batch, 0, b"original").unwrap();
        let hash = batch.files[0].received_sha256.clone().unwrap();
        finish_fixture(&jobs, &fixture_catalog(&jobs), &mut batch).unwrap();
        let destination = jobs.root().join("image.CR3");
        assert!(!staged.exists());
        let stamp: String = jobs
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT stamp FROM import_file_digests WHERE library_id='lib' AND path=?",
                [destination.to_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<DigestStamp>(&stamp).unwrap(),
            DigestStamp::read(&destination).unwrap()
        );
        assert_eq!(file_digest(&jobs, "lib", &destination).unwrap(), hash);
        assert!(!group_pending_publication(&jobs, "lib", &[destination]).unwrap());
    }

    #[test]
    fn structure_preserves_directories_and_scopes_deduplication_and_reservations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("photos");
        std::fs::create_dir_all(root.join("card/day")).unwrap();
        std::fs::write(root.join("IMG.CR3"), b"original").unwrap();
        std::fs::write(root.join("card/day/IMG.CR3"), b"original").unwrap();
        let db = dir.path().join("jobs.sqlite");
        let jobs = Jobs::open(&db, &root).unwrap();
        jobs.add_folder("lib", ".").unwrap();
        let store = crate::store::Store::open(&dir.path().join("catalog.sqlite"), true).unwrap();
        let existing = jobs.root().join("card/day/IMG.CR3");
        let hash = crate::media::sha256_file(&existing).unwrap();
        store.ingest_original("lib", existing.to_str().unwrap(),
            &json!({"contentHash":hash,"sizeBytes":8,"role":"raw_original"}),
            &json!({"originalFilename":"IMG.CR3","contentFingerprint":hash,"metadataFingerprint":"test","rating":0,"flagState":"unflagged","tags":[],"createdAt":"2024-01-01T00:00:00Z","updatedAt":"2024-01-01T00:00:00Z"})).unwrap();
        let input = structure_input(
            jobs.root(),
            &["card/day/IMG.CR3", "card/day/IMG.CR3.xmp", "other/IMG.CR3"],
            true,
        );
        let batch = prepare(&jobs, "lib", input.clone()).unwrap();
        assert!(
            batch
                .files
                .iter()
                .all(|file| !file.skipped && !file.matched)
        );
        let batch = stage_and_finish(&jobs, batch, &[b"original".as_slice(); 3]).unwrap();
        assert_eq!(
            batch
                .files
                .iter()
                .map(|f| (f.file_name.as_str(), f.skipped))
                .collect::<Vec<_>>(),
            vec![
                ("card/day/IMG.CR3", true),
                ("card/day/IMG.CR3.xmp", false),
                ("other/IMG.CR3", true)
            ]
        );
        assert!(!root.join("other").exists());
        let mut changed = input.clone();
        changed.preserve_structure = false;
        assert!(
            prepare(&jobs, "lib", changed)
                .unwrap_err()
                .to_string()
                .contains("another manifest")
        );
        drop(jobs);
        let jobs = Jobs::open(&db, &root).unwrap();
        let resumed = prepare(&jobs, "lib", input).unwrap();
        assert!(resumed.preserve_structure);
        assert_eq!(resumed.files[1].file_name, "card/day/IMG.CR3.xmp");
        let next = prepare(
            &jobs,
            "lib",
            structure_input(jobs.root(), &["card/day/IMG.CR3", "other/IMG.CR3"], false),
        )
        .unwrap();
        let next = stage_and_finish(&jobs, next, &[b"original".as_slice(); 2]).unwrap();
        assert_eq!(
            next.files
                .iter()
                .map(|f| f.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["card/day/IMG (1).CR3", "other/IMG.CR3"]
        );
        let mut direct = structure_input(&jobs.root().join("card/day"), &["IMG.CR3"], false);
        direct.preserve_structure = false;
        let direct = prepare(&jobs, "lib", direct).unwrap();
        assert_eq!(
            stage_and_finish(&jobs, direct, &[b"original"])
                .unwrap()
                .files[0]
                .file_name,
            "IMG (2).CR3"
        );
    }

    #[test]
    fn structure_rejects_symlink_and_excluded_parents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("photos");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("escape")).unwrap();
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), &root).unwrap();
        jobs.add_folder("lib", ".").unwrap();
        for path in [
            "escape/nested/IMG.CR3",
            "../IMG.CR3",
            ".hidden/IMG.CR3",
            "@eaDir/IMG.CR3",
            "#recycle/IMG.CR3",
        ] {
            assert!(
                prepare(&jobs, "lib", structure_input(jobs.root(), &[path], false)).is_err(),
                "{path}"
            );
        }
        let legacy: Prepare = serde_json::from_value(
            json!({"id":uuid::Uuid::new_v4().to_string(), "targetPath":root, "files":[]}),
        )
        .unwrap();
        assert!(!legacy.preserve_structure);
    }

    #[test]
    fn pipeline_completion_waits_for_index_and_both_thumbnail_sizes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let originals = dir.path().join("photos");
        std::fs::create_dir(&originals)?;
        let keeps = dir.path().join("keeps");
        let state = AppState {
            previews: Arc::new(crate::previews::PreviewStorage::new(
                &keeps,
                Some(&originals),
                "http://localhost",
                "test",
            )?),
            store: Arc::new(crate::store::Store::open(
                &keeps.join("db/control.sqlite"),
                true,
            )?),
            jobs: Arc::new(Jobs::open(&keeps.join("db/jobs.sqlite"), &originals)?),
            access_token: String::new(),
            library_id: "lib".into(),
            original_root_names: Default::default(),
        };
        state.jobs.add_folder("lib", ".")?;
        let mut batch = prepare(
            &state.jobs,
            "lib",
            structure_input(
                state.jobs.root(),
                &["photo.jpg", "photo.CR3", "photo.jpg.xmp", "second.jpg"],
                false,
            ),
        )?;
        let pending = pipeline_status(&state, "lib", &batch.id)?;
        assert_eq!(pending["indexedFiles"], 0);
        assert_eq!(pending["indexTotal"], 2);
        assert_eq!(pending["thumbnailTotal"], 2);
        assert_eq!(pending["thumbnailCompleted"], 0);
        batch.finished = true;
        save(&state.jobs.db.lock().unwrap(), "lib", &batch)?;
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["status"],
            "indexing"
        );
        state.store.lock()?.execute("INSERT INTO catalog_assets(library_id,id,snapshot,content_hash,fingerprint,sort_time,filename,rating,flag,color,trashed) VALUES('lib','asset','{}','hash','fp','2024-01-01','photo.jpg',0,'none',NULL,0)",[])?;
        state.store.lock()?.execute(
            "INSERT INTO catalog_physical_files(library_id,path,asset_id,content_hash,role) VALUES('lib',?,'asset','hash','jpeg_original')",
            [state.jobs.root().join("photo.jpg").to_str().unwrap()],
        )?;
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["indexedFiles"],
            0
        );
        state.store.lock()?.execute(
            "INSERT INTO catalog_physical_files(library_id,path,asset_id,content_hash,role) VALUES('lib',?,'asset','hash','raw_original')",
            [state.jobs.root().join("photo.CR3").to_str().unwrap()],
        )?;
        let first = pipeline_status(&state, "lib", &batch.id)?;
        assert_eq!(first["indexedFiles"], 1);
        assert_eq!(first["indexTotal"], 2);
        assert_eq!(first["thumbnailTotal"], 2);
        assert_eq!(first["thumbnailCompleted"], 0);
        state.store.lock()?.execute("INSERT INTO catalog_assets(library_id,id,snapshot,content_hash,fingerprint,sort_time,filename,rating,flag,color,trashed) VALUES('lib','second','{}','hash2','fp2','2024-01-01','second.jpg',0,'none',NULL,0)",[])?;
        state.store.lock()?.execute(
            "INSERT INTO catalog_physical_files(library_id,path,asset_id,content_hash,role) VALUES('lib',?,'second','hash2','jpeg_original')",
            [state.jobs.root().join("second.jpg").to_str().unwrap()],
        )?;
        state.store.reconcile_cache()?;
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["status"],
            "thumbnails"
        );
        state.store.lock()?.execute(
            "INSERT INTO import_compute_leases VALUES('lib',?1,?2,'client',0)",
            params![
                batch.id,
                state.jobs.root().join("photo.jpg").to_str().unwrap()
            ],
        )?;
        let expired = pipeline_status(&state, "lib", &batch.id)?;
        assert_eq!(expired["status"], "failed");
        assert!(expired["error"].as_str().unwrap().contains("手动继续"));
        state.store.lock()?.execute(
            "UPDATE import_compute_leases SET expires_at=unixepoch()+3600",
            [],
        )?;
        state.store.lock()?.execute(
            "UPDATE media_cache SET status='ready',thumbnail=?",
            [json!({"version":"preview"}).to_string()],
        )?;
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["status"],
            "thumbnails"
        );
        state.store.lock()?.execute(
            "UPDATE media_cache SET browse_thumbnail=?",
            [
                json!({"sourceThumbnailVersion":"preview","spec":crate::browse_cache::SPEC})
                    .to_string(),
            ],
        )?;
        let complete = pipeline_status(&state, "lib", &batch.id)?;
        assert_eq!(complete["status"], "finished");
        assert_eq!(complete["indexedFiles"], 2);
        assert_eq!(complete["indexTotal"], 2);
        assert_eq!(complete["thumbnailCompleted"], 2);
        assert_eq!(complete["thumbnailTotal"], 2);
        state.store.lock()?.execute("UPDATE media_cache SET browse_thumbnail=NULL,browse_attempts=4,browse_last_error='encoder failed'",[])?;
        let failed = pipeline_status(&state, "lib", &batch.id)?;
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error"], "encoder failed");
        Ok(())
    }
    #[tokio::test]
    async fn structure_finish_publishes_nested_files_and_enqueues_group_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("photos");
        std::fs::create_dir(&root).unwrap();
        let keeps = dir.path().join("keeps");
        let previews = crate::previews::PreviewStorage::new(
            &keeps,
            Some(&root),
            "http://localhost",
            "test-preview-key-01234567890123456789",
        )
        .unwrap();
        let state = Arc::new(AppState {
            store: Arc::new(
                crate::store::Store::open(&keeps.join("db/control_plane.sqlite"), true).unwrap(),
            ),
            previews: Arc::new(previews),
            jobs: Arc::new(Jobs::open(&keeps.join("db/jobs.sqlite"), &root).unwrap()),
            access_token: String::new(),
            library_id: "lib".into(),
            original_root_names: Default::default(),
        });
        state.jobs.add_folder("lib", ".").unwrap();
        let batch = prepare(
            &state.jobs,
            "lib",
            structure_input(
                state.jobs.root(),
                &["card/day/IMG.CR3", "card/day/IMG.CR3.xmp", "other/IMG.CR3"],
                false,
            ),
        )
        .unwrap();
        for file in &batch.files {
            assert!(
                upload(
                    State(state.clone()),
                    Path(("lib".into(), batch.id.clone(), file.input.id.clone())),
                    axum::http::HeaderMap::new(),
                    Body::from("original")
                )
                .await
                .is_ok()
            );
        }
        assert!(!root.join("card").exists());
        std::os::unix::fs::symlink(dir.path(), root.join("card")).unwrap();
        let mut requested = load(&state.jobs.db.lock().unwrap(), "lib", &batch.id).unwrap();
        requested.finish_requested = true;
        save(&state.jobs.db.lock().unwrap(), "lib", &requested).unwrap();
        assert!(finish_batch(&state.jobs, &state.store, "lib", &batch.id, None).is_err());
        std::fs::remove_file(root.join("card")).unwrap();
        assert!(!dir.path().join("day").exists());
        let Json(submitted) = finish(
            State(state.clone()),
            Path(("lib".into(), batch.id.clone())),
            Query(FinishQuery { asynchronous: true }),
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(submitted["status"], "publishing");
        assert_eq!(submitted["completedFiles"], 0);
        let Json(progress) =
            finish_status(State(state.clone()), Path(("lib".into(), batch.id.clone())))
                .await
                .ok()
                .unwrap();
        assert_eq!(progress, submitted);
        assert!(!root.join("card").exists());
        // Model both crash windows: a hard link before checkpoint, and a durable
        // checkpoint whose staging link has not yet been cleaned up.
        let mut checkpointed = load(&state.jobs.db.lock().unwrap(), "lib", &batch.id).unwrap();
        for file in &mut checkpointed.files {
            file.awaiting_plan = false;
            file.publication_pending = true;
        }
        for (index, file) in checkpointed.files.iter_mut().take(2).enumerate() {
            let output = root.join(&file.file_name);
            std::fs::create_dir_all(output.parent().unwrap()).unwrap();
            std::fs::hard_link(staging(&root, &batch.id, &file.input.id), output).unwrap();
            file.published = index == 0;
        }
        save(&state.jobs.db.lock().unwrap(), "lib", &checkpointed).unwrap();
        let rewritten = root.join("metadata-rewrite.tmp");
        std::fs::write(&rewritten, b"original").unwrap();
        std::fs::rename(&rewritten, root.join(&checkpointed.files[0].file_name)).unwrap();
        assert!(
            !same_file(
                &staging(&root, &batch.id, &checkpointed.files[0].input.id),
                &root.join(&checkpointed.files[0].file_name)
            )
            .unwrap()
        );
        let recovered = Arc::new(Jobs::open(&keeps.join("db/jobs.sqlite"), &root).unwrap());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = std::thread::spawn({
            let (jobs, store, stop) = (recovered.clone(), state.store.clone(), stop.clone());
            move || run(jobs, store, stop)
        });
        let started = std::time::Instant::now();
        let result = loop {
            let result = status(&recovered, "lib", &batch.id).unwrap();
            if result["status"] == "finished" {
                break result;
            }
            assert_ne!(result["status"], "failed", "{result}");
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        worker.join().unwrap().unwrap();
        assert_eq!(result["completedFiles"], 3);
        assert_eq!(result["job"]["scopeKind"], "file");
        for file in &batch.files {
            assert!(!staging(&root, &batch.id, &file.input.id).exists());
        }
        for file in &batch.files {
            assert_eq!(
                std::fs::read(root.join(&file.file_name)).unwrap(),
                b"original"
            );
        }
        let resumed = load(&state.jobs.db.lock().unwrap(), "lib", &batch.id).unwrap();
        assert!(resumed.finished && resumed.files.iter().all(|f| f.published));
    }

    #[test]
    fn completed_groups_wait_for_finish_and_legacy_groups_resume_in_place() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path())?;
        let folder = jobs.add_folder("lib", ".")?;
        let store = fixture_catalog(&jobs);
        let input = structure_input(
            jobs.root(),
            &["first.CR3", "first.CR3.xmp", "second.CR3"],
            true,
        );
        let mut batch = prepare(&jobs, "lib", input.clone())?;
        for index in 0..2 {
            stage_fixture(&mut batch, index, b"original")?;
        }
        save(&jobs.db.lock().unwrap(), "lib", &batch)?;
        assert_eq!(
            finish_batch(&jobs, &store, "lib", &batch.id, None)?["status"],
            "uploading"
        );
        assert_eq!(status(&jobs, "lib", &batch.id)?["completedFiles"], 0);
        assert!(jobs.jobs(10)?.is_empty());
        assert!(!jobs.root().join("first.CR3").exists());
        assert!(!jobs.root().join("first.CR3.xmp").exists());

        for file in &mut batch.files {
            file.awaiting_plan = false;
        }
        for file in &mut batch.files[..2] {
            file.matched = true;
            file.file_name = file.file_name.replacen("first", "first (1)", 1);
            let staged = staging(jobs.root(), &batch.id, &file.input.id);
            let output = jobs.root().join(&file.file_name);
            std::fs::hard_link(&staged, &output)?;
            std::fs::remove_file(&staged)?;
            file.published = true;
            file.publication_pending = false;
        }
        let published = jobs.root().join("first (1).CR3");
        let inode = std::fs::metadata(&published)?.ino();
        let old_job = jobs.enqueue_manual_file(&folder.id, &published)?;
        batch
            .group_jobs
            .insert("/first (1)".into(), old_job.id.clone());
        let mut legacy = serde_json::to_value(&batch)?;
        for file in legacy["files"].as_array_mut().unwrap() {
            file.as_object_mut().unwrap().remove("awaitingPlan");
        }
        jobs.db.lock().unwrap().execute(
            "UPDATE imports SET manifest=? WHERE id=?",
            params![legacy.to_string(), batch.id],
        )?;
        let mut resumed = prepare(&jobs, "lib", input)?;
        assert!(
            resumed.files[..2]
                .iter()
                .all(|f| f.uploaded && f.published && f.matched)
        );
        assert!(!resumed.files[2].uploaded && !resumed.files[2].matched);
        stage_fixture(&mut resumed, 2, b"original")?;
        let done = finish_fixture(&jobs, &store, &mut resumed)?;
        assert!(done.finished && done.files.iter().all(|f| f.published && f.matched));
        assert_eq!(std::fs::metadata(&published)?.ino(), inode);
        assert_eq!(std::fs::read(published)?, b"original");
        assert_eq!(
            std::fs::read(jobs.root().join("first (1).CR3.xmp"))?,
            b"original"
        );
        assert_eq!(std::fs::read(jobs.root().join("second.CR3"))?, b"original");
        assert_eq!(done.group_jobs.get("/first (1)"), Some(&old_job.id));
        assert_eq!(jobs.jobs(10)?.len(), 2);
        execute_finish(&jobs, &store, "lib", &batch.id, None)?;
        assert_eq!(jobs.jobs(10)?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn resume_requeues_failed_group_and_clears_publication_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let input = structure_input(state.jobs.root(), &["first.CR3", "second.CR3"], false);
        let mut batch = prepare(&state.jobs, "lib", input.clone())?;
        for i in 0..2 {
            stage_fixture(&mut batch, i, b"original")?;
        }
        let mut batch = finish_fixture(&state.jobs, &state.store, &mut batch)?;
        let old_job = batch.group_jobs.values().next().unwrap().clone();
        state.jobs.db.lock().unwrap().execute(
            "UPDATE jobs SET status='failed',failed=1,error='synthetic index failure' WHERE id=?",
            [&old_job],
        )?;
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["status"],
            "failed"
        );
        batch.finish_error = Some("synthetic publication failure".into());
        save(&state.jobs.db.lock().unwrap(), "lib", &batch)?;
        let _ = finish(
            State(state.clone()),
            Path(("lib".into(), batch.id.clone())),
            Query(FinishQuery { asynchronous: true }),
        )
        .await
        .ok()
        .context("resume failed finish")?;
        let resumed = load(&state.jobs.db.lock().unwrap(), "lib", &batch.id)?;
        assert!(resumed.finish_error.is_none());
        assert_ne!(resumed.group_jobs.values().next().unwrap(), &old_job);
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["status"],
            "indexing"
        );
        assert!(resumed.files.iter().all(|f| f.uploaded));
        Ok(())
    }

    #[test]
    fn legacy_indexed_group_with_new_companion_is_published_and_reindexed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let jobs = &state.jobs;
        let mut input =
            structure_input(jobs.root(), &["A/IMG.CR3", "B/IMG.CR3", "B/IMG.HEIC"], true);
        input.preserve_structure = false;
        input.files[2].sha256 = None;
        let mut batch = prepare(jobs, "lib", input)?;
        let raw = jobs.root().join("IMG.CR3");
        std::fs::write(&raw, b"original")?;
        fixture_original(&state.store, &raw);
        let legacy = &mut batch.files[0];
        legacy.file_name = "IMG.CR3".into();
        legacy.received_sha256 = legacy.input.sha256.clone();
        legacy.awaiting_plan = false;
        legacy.matched = true;
        legacy.uploaded = true;
        legacy.published = true;
        let folder = jobs.folders()?.pop().context("missing folder")?;
        let old_job = jobs.enqueue_manual_file(&folder.id, &raw)?;
        jobs.db.lock().unwrap().execute(
            "UPDATE jobs SET status='completed' WHERE id=?",
            [&old_job.id],
        )?;
        batch.group_jobs.insert("/img".into(), old_job.id.clone());
        stage_fixture(&mut batch, 1, b"original")?;
        stage_fixture(&mut batch, 2, b"new heic")?;
        batch.finish_requested = true;
        save(&jobs.db.lock().unwrap(), "lib", &batch)?;

        let stop = std::sync::atomic::AtomicBool::new(true);
        let paused = finish_batch(jobs, &state.store, "lib", &batch.id, Some(&stop))?;
        assert_eq!(paused["status"], "publishing");
        let checkpoint = load(&jobs.db.lock().unwrap(), "lib", &batch.id)?;
        assert!(checkpoint.files[1].skipped && checkpoint.files[1].file_name == "IMG.CR3");
        assert!(!checkpoint.files[2].published && checkpoint.group_jobs.is_empty());
        let finished = execute_finish(jobs, &state.store, "lib", &batch.id, None)?;
        assert_eq!(finished["status"], "finished");
        let done = load(&jobs.db.lock().unwrap(), "lib", &batch.id)?;
        assert!(done.finished && done.files.iter().all(|f| f.published));
        let new_job = done.group_jobs.get("/img").context("missing reindex job")?;
        assert_ne!(new_job, &old_job.id);
        assert_eq!(
            jobs.job(new_job)?.context("missing queued job")?.status,
            "pending"
        );
        assert_eq!(jobs.jobs(10)?.len(), 2);
        assert_eq!(std::fs::read(raw)?, b"original");
        assert_eq!(std::fs::read(jobs.root().join("IMG.HEIC"))?, b"new heic");
        Ok(())
    }

    #[tokio::test]
    async fn first_finish_retries_failed_index_job_from_legacy_upload() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let jobs = &state.jobs;
        let mut input = structure_input(jobs.root(), &["first.CR3", "second.CR3"], true);
        input.files[1].sha256 = None;
        let mut batch = prepare(jobs, "lib", input)?;
        let first = &mut batch.files[0];
        first.awaiting_plan = false;
        first.matched = true;
        first.uploaded = true;
        first.published = true;
        first.received_sha256 = first.input.sha256.clone();
        let path = jobs.root().join("first.CR3");
        std::fs::write(&path, b"original")?;
        let folder = jobs.folders()?.pop().unwrap();
        let old_job = jobs.enqueue_manual_file(&folder.id, &path)?;
        jobs.db.lock().unwrap().execute(
            "UPDATE jobs SET status='failed',failed=1,error='legacy index failure' WHERE id=?",
            [&old_job.id],
        )?;
        batch.group_jobs.insert("/first".into(), old_job.id.clone());
        batch.files[1].awaiting_plan = false;
        stage_fixture(&mut batch, 1, b"newbytes")?;
        save(&jobs.db.lock().unwrap(), "lib", &batch)?;
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["status"],
            "uploading"
        );
        let _ = finish(
            State(state.clone()),
            Path(("lib".into(), batch.id.clone())),
            Query(FinishQuery {
                asynchronous: false,
            }),
        )
        .await
        .ok()
        .context("finish legacy import")?;
        let finished = load(&jobs.db.lock().unwrap(), "lib", &batch.id)?;
        assert!(finished.finished);
        assert_ne!(finished.group_jobs.get("/first"), Some(&old_job.id));
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["status"],
            "indexing"
        );
        assert_eq!(std::fs::read(path)?, b"original");
        assert_eq!(std::fs::read(jobs.root().join("second.CR3"))?, b"newbytes");
        Ok(())
    }

    #[test]
    fn publication_checkpoint_preserves_newer_manifest_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path())?;
        jobs.add_folder("lib", ".")?;
        let input = structure_input(jobs.root(), &["first.CR3", "second.CR3"], false);
        let mut snapshot = prepare(&jobs, "lib", input)?;
        let mut latest = snapshot.clone();
        stage_fixture(&mut latest, 0, b"original")?;
        stage_fixture(&mut latest, 1, b"original")?;
        latest.finish_requested = true;
        save(&jobs.db.lock().unwrap(), "lib", &latest)?;
        let staged = staging(jobs.root(), &snapshot.id, &snapshot.files[0].input.id);
        let output = jobs.root().join("first.CR3");
        std::fs::hard_link(&staged, &output)?;
        snapshot.files[0].published = true;
        publish_checkpoint(
            &jobs,
            "lib",
            &snapshot,
            &mut vec![(staged, jobs.root().to_owned())],
        )?;
        let merged = load(&jobs.db.lock().unwrap(), "lib", &snapshot.id)?;
        assert!(merged.finish_requested && merged.files[0].published && merged.files[1].uploaded);
        assert_eq!(
            merged.files[1].received_sha256,
            latest.files[1].received_sha256
        );
        Ok(())
    }

    #[test]
    fn failed_directory_flush_preserves_staging_and_unpublished_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path()).unwrap();
        jobs.add_folder("lib", ".").unwrap();
        let mut batch = prepare(
            &jobs,
            "lib",
            structure_input(jobs.root(), &["image.CR3"], false),
        )
        .unwrap();
        let staged = staging(jobs.root(), &batch.id, &batch.files[0].input.id);
        std::fs::write(&staged, b"original").unwrap();
        batch.files[0].published = true;
        let mut checkpoint = vec![(staged.clone(), dir.path().join("missing-directory"))];
        assert!(publish_checkpoint(&jobs, "lib", &batch, &mut checkpoint).is_err());
        assert!(staged.is_file());
        assert_eq!(checkpoint.len(), 1);
        assert!(
            !load(&jobs.db.lock().unwrap(), "lib", &batch.id)
                .unwrap()
                .files[0]
                .published
        );
    }

    #[test]
    fn large_finish_checkpoints_release_database_and_repeated_finish_reuses_job() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("photos");
        std::fs::create_dir(&root).unwrap();
        let jobs = Arc::new(Jobs::open(&dir.path().join("jobs.sqlite"), &root).unwrap());
        jobs.add_folder("lib", ".").unwrap();
        let names: Vec<_> = (0..256).map(|index| format!("image-{index}.CR3")).collect();
        let paths: Vec<_> = names.iter().map(String::as_str).collect();
        let mut batch = prepare(&jobs, "lib", structure_input(jobs.root(), &paths, false)).unwrap();
        for index in 0..batch.files.len() {
            stage_fixture(&mut batch, index, b"original").unwrap();
        }
        batch.finish_requested = true;
        save(&jobs.db.lock().unwrap(), "lib", &batch).unwrap();
        let stopping = std::sync::atomic::AtomicBool::new(true);
        assert_eq!(
            finish_batch(
                &jobs,
                &fixture_catalog(&jobs),
                "lib",
                &batch.id,
                Some(&stopping)
            )
            .unwrap()["status"],
            "publishing"
        );
        assert!(
            !load(&jobs.db.lock().unwrap(), "lib", &batch.id)
                .unwrap()
                .finished
        );
        assert!(jobs.jobs(100).unwrap().is_empty());
        let worker = std::thread::spawn({
            let (jobs, id) = (jobs.clone(), batch.id.clone());
            move || finish_batch(&jobs, &fixture_catalog(&jobs), "lib", &id, None).unwrap()
        });
        let mut observed_checkpoint = false;
        while !worker.is_finished() {
            let current = load(&jobs.db.lock().unwrap(), "lib", &batch.id).unwrap();
            let published = current.files.iter().filter(|file| file.published).count();
            if (32..256).contains(&published) {
                observed_checkpoint = true;
                assert!(!current.finished);
            }
            std::thread::yield_now();
        }
        let result = worker.join().unwrap();
        assert!(
            observed_checkpoint,
            "database must remain accessible between publication checkpoints"
        );
        let repeated =
            finish_batch(&jobs, &fixture_catalog(&jobs), "lib", &batch.id, None).unwrap();
        assert_eq!(result["job"]["id"], repeated["job"]["id"]);
        assert_eq!(jobs.jobs(1000).unwrap().len(), 256);
        assert!(
            batch
                .files
                .iter()
                .all(|file| root.join(&file.file_name).is_file())
        );
    }

    #[test]
    fn source_directory_case_separates_flattened_groups_and_sidecar_forms() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path())?;
        jobs.add_folder("lib", ".")?;
        let mut input = structure_input(
            jobs.root(),
            &[
                "Trip/IMG.NEF",
                "Trip/img.jpg",
                "Trip/img.xmp",
                "Trip/IMG.NEF.xmp",
                "trip/IMG.NEF",
            ],
            false,
        );
        input.preserve_structure = false;
        let batch = prepare(&jobs, "lib", input)?;
        let result = stage_and_finish(&jobs, batch, &[b"original".as_slice(); 5])?;
        assert_eq!(result.group_jobs.len(), 2);
        assert_eq!(
            result
                .files
                .iter()
                .map(|f| f.file_name.as_str())
                .collect::<Vec<_>>(),
            [
                "IMG.NEF",
                "IMG.jpg",
                "IMG.xmp",
                "IMG.NEF.xmp",
                "IMG (1).NEF",
            ]
        );
        Ok(())
    }

    #[test]
    fn sidecar_case_matches_original_destination() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path()).unwrap();
        jobs.add_folder("lib", ".").unwrap();
        let files = ["folder/img.XMP", "folder/IMG.cr3", "folder/img.CR3.XmP"]
            .iter()
            .map(|p| InputFile {
                id: uuid::Uuid::new_v4().to_string(),
                relative_path: p.to_string(),
                size: 1,
                sha256: None,
            })
            .collect();
        let batch = prepare(
            &jobs,
            "lib",
            Prepare {
                id: uuid::Uuid::new_v4().to_string(),
                target_path: jobs.root().to_str().unwrap().into(),
                deduplicate: false,
                preserve_structure: false,
                files,
            },
        )
        .unwrap();
        let batch = stage_and_finish(&jobs, batch, &[b"x".as_slice(); 3]).unwrap();
        assert_eq!(
            batch
                .files
                .iter()
                .map(|f| f.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["IMG.xmp", "IMG.cr3", "IMG.cr3.xmp"]
        );
    }
    #[test]
    fn jpeg_import_keeps_sidecars_together_on_name_collision() {
        for extension in ["JPG", "JpEg"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("photos");
            std::fs::create_dir(&root).unwrap();
            let original = root.join(format!("IMG.{extension}"));
            std::fs::write(&original, b"existing").unwrap();
            let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), &root).unwrap();
            jobs.add_folder("lib", ".").unwrap();
            fixture_original(
                &fixture_catalog(&jobs),
                &jobs.root().join(original.file_name().unwrap()),
            );
            let paths = [
                format!("deep/nested/IMG.{extension}"),
                "deep/nested/img.XMP".into(),
                format!("deep/nested/img.{}.XmP", extension.to_lowercase()),
            ];
            let batch = prepare(
                &jobs,
                "lib",
                Prepare {
                    id: uuid::Uuid::new_v4().to_string(),
                    target_path: jobs.root().to_str().unwrap().into(),
                    deduplicate: false,
                    preserve_structure: false,
                    files: paths
                        .iter()
                        .map(|path| InputFile {
                            id: uuid::Uuid::new_v4().to_string(),
                            relative_path: path.clone(),
                            size: 1,
                            sha256: None,
                        })
                        .collect(),
                },
            )
            .unwrap();
            let batch = stage_and_finish(&jobs, batch, &[b"x".as_slice(); 3]).unwrap();
            assert_eq!(
                batch
                    .files
                    .iter()
                    .map(|f| f.file_name.clone())
                    .collect::<Vec<_>>(),
                vec![
                    format!("IMG (1).{extension}"),
                    "IMG (1).xmp".into(),
                    format!("IMG (1).{extension}.xmp"),
                ]
            );
            assert_eq!(std::fs::read(original).unwrap(), b"existing");
        }
    }
    #[test]
    fn reservations_survive_restart_and_avoid_other_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("photos");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("IMG.CR3"), b"existing").unwrap();
        let db = dir.path().join("jobs.sqlite");
        let jobs = Jobs::open(&db, &root).unwrap();
        jobs.add_folder("lib", ".").unwrap();
        fixture_original(&fixture_catalog(&jobs), &jobs.root().join("IMG.CR3"));
        let input = Prepare {
            id: uuid::Uuid::new_v4().to_string(),
            target_path: jobs.root().to_str().unwrap().into(),
            deduplicate: false,
            preserve_structure: false,
            files: vec![InputFile {
                id: uuid::Uuid::new_v4().to_string(),
                relative_path: "card/IMG.HEIC".into(),
                size: 1,
                sha256: None,
            }],
        };
        let store = fixture_catalog(&jobs);
        let mut batch = prepare(&jobs, "lib", input.clone()).unwrap();
        stage_fixture(&mut batch, 0, b"x").unwrap();
        batch.finish_requested = true;
        save(&jobs.db.lock().unwrap(), "lib", &batch).unwrap();
        let stopping = std::sync::atomic::AtomicBool::new(true);
        finish_batch(&jobs, &store, "lib", &batch.id, Some(&stopping)).unwrap();
        let batch = load(&jobs.db.lock().unwrap(), "lib", &batch.id).unwrap();
        assert_eq!(batch.files[0].file_name, "IMG (1).HEIC");
        assert!(!batch.files[0].published && !jobs.root().join("IMG (1).HEIC").exists());
        drop(jobs);
        let jobs = Jobs::open(&db, &root).unwrap();
        let resumed = prepare(&jobs, "lib", input.clone()).unwrap();
        assert_eq!(resumed.files[0].file_name, batch.files[0].file_name);
        let mut other = input;
        other.id = uuid::Uuid::new_v4().to_string();
        let other = prepare(&jobs, "lib", other).unwrap();
        assert_eq!(
            stage_and_finish(&jobs, other, &[b"x"]).unwrap().files[0].file_name,
            "IMG (2).HEIC"
        );
    }
    #[test]
    fn finish_matches_complete_groups_against_current_destination() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let jobs = &state.jobs;
        let store = &state.store;
        let target = jobs.root().join("target");
        std::fs::create_dir(&target)?;
        std::fs::write(jobs.root().join("outside.CR3"), b"outside!")?;
        std::fs::write(target.join("first.CR3"), b"original")?;
        fixture_original(store, &target.join("first.CR3"));
        let mut input = structure_input(&target, &["first.CR3", "first.xmp", "second.CR3"], true);
        for file in &mut input.files {
            file.sha256 = None;
        }
        let mut batch = prepare(jobs, "lib", input.clone())?;
        assert!(batch.files.iter().all(|f| !f.matched && !f.uploaded));
        stage_fixture(&mut batch, 0, b"original")?;
        save(&jobs.db.lock().unwrap(), "lib", &batch)?;
        let mut changed = input.clone();
        changed.files[0].sha256 = Some("0".repeat(64));
        assert!(prepare(jobs, "lib", changed).is_err());
        let resumed = prepare(jobs, "lib", input)?;
        assert!(resumed.files[0].uploaded && !resumed.files[1].uploaded);
        assert!(resumed.files.iter().all(|f| !f.matched));
        stage_fixture(&mut batch, 1, b"original")?;
        stage_fixture(&mut batch, 2, b"latefile")?;
        std::fs::write(target.join("late.CR3"), b"latefile")?;
        fixture_original(store, &target.join("late.CR3"));
        let done = finish_fixture(jobs, store, &mut batch)?;
        assert_eq!(
            done.files
                .iter()
                .map(|f| (f.file_name.as_str(), f.skipped))
                .collect::<Vec<_>>(),
            [
                ("first.CR3", true),
                ("first.xmp", false),
                ("late.CR3", true)
            ]
        );
        for file in &done.files {
            assert!(!staging(&target, &batch.id, &file.input.id).exists());
        }
        let empty = jobs.root().join("empty");
        std::fs::create_dir(&empty)?;
        let mut other = structure_input(&empty, &["new.CR3"], true);
        other.files[0].sha256 = None;
        let mut other = prepare(jobs, "lib", other)?;
        stage_fixture(&mut other, 0, b"outside!")?;
        assert!(!finish_fixture(jobs, store, &mut other)?.files[0].skipped);
        Ok(())
    }

    #[tokio::test]
    async fn repeated_source_groups_can_share_one_existing_file_and_compute_lease() -> Result<()> {
        use tower::ServiceExt;
        let dir = tempfile::tempdir()?;
        let state = fixture_state(dir.path())?;
        let jobs = &state.jobs;
        let store = &state.store;
        let existing = jobs.root().join("existing.CR3");
        std::fs::write(&existing, b"original")?;
        fixture_original(store, &existing);
        let mut input = structure_input(jobs.root(), &["A/photo.CR3", "B/photo.CR3"], true);
        input.preserve_structure = false;
        let mut batch = prepare(jobs, "lib", input)?;
        reserve_compute(store, "lib", &batch, Some("mac"))?;
        for index in 0..2 {
            stage_fixture(&mut batch, index, b"original")?;
        }
        let done = finish_fixture(jobs, store, &mut batch)?;
        assert!(
            done.files
                .iter()
                .all(|f| f.skipped && f.file_name == "existing.CR3")
        );
        assert_eq!(done.group_jobs.len(), 1);
        let leases: Vec<String> = store
            .read()?
            .prepare("SELECT path FROM import_compute_leases")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(leases, [existing.to_str().unwrap()]);
        jobs.db.lock().unwrap().execute(
            "UPDATE jobs SET status='completed' WHERE id=?",
            [done.job_id.context("missing index job")?],
        )?;
        store.reconcile_cache()?;
        store.lock()?.execute(
            "UPDATE media_cache SET status='ready',thumbnail=?,browse_thumbnail=?",
            params![
                json!({"version":"preview"}).to_string(),
                json!({"sourceThumbnailVersion":"preview","spec":crate::browse_cache::SPEC})
                    .to_string()
            ],
        )?;
        assert_eq!(
            pipeline_status(&state, "lib", &batch.id)?["status"],
            "finished"
        );
        store
            .lock()?
            .execute("UPDATE import_compute_leases SET expires_at=0", [])?;
        let response = router()
            .with_state(state)
            .oneshot(
                axum::http::Request::get(format!("/libraries/lib/imports/{}/finish", batch.id))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let result: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(result["status"], "finished", "{result}");
        assert_eq!(result["indexTotal"], 1);
        assert_eq!(result["indexedFiles"], 1);
        assert_eq!(result["thumbnailCompleted"], 1);
        Ok(())
    }

    #[test]
    fn cross_directory_skip_requires_every_original_on_disk_at_match_and_cleanup() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        for (replace_raw_before_match, include_heif) in
            [(true, true), (false, false), (false, true)]
        {
            let dir = tempfile::tempdir()?;
            let state = fixture_state(dir.path())?;
            let (jobs, store) = (&state.jobs, &state.store);
            let existing = jobs.root().join("existing");
            let target = jobs.root().join("target");
            std::fs::create_dir(&existing)?;
            std::fs::create_dir(&target)?;
            let raw = existing.join("retained.CR3");
            let heif = existing.join("retained.HEIC");
            std::fs::write(&raw, b"original")?;
            let asset = fixture_original(store, &raw);
            if include_heif {
                std::fs::write(&heif, b"heifdata")?;
                crate::physical_files::publish(
                    &*store.lock()?,
                    "lib",
                    &asset,
                    heif.to_str().unwrap(),
                    &crate::media::sha256_file(&heif)?,
                    "heif_original",
                    true,
                )?;
            }
            if replace_raw_before_match {
                std::fs::write(&raw, b"replaced")?;
            }
            let mut input = structure_input(&target, &["photo.CR3", "photo.HEIC"], true);
            for file in &mut input.files {
                file.sha256 = None;
            }
            let mut batch = prepare(jobs, "lib", input)?;
            stage_fixture(&mut batch, 0, b"original")?;
            stage_fixture(&mut batch, 1, b"heifdata")?;
            batch.finish_requested = true;
            save(&jobs.db.lock().unwrap(), "lib", &batch)?;
            plan_batch(jobs, store, "lib", &target, &mut batch)?;
            let staged_raw = staging(&target, &batch.id, &batch.files[0].input.id);
            let staged_heif = staging(&target, &batch.id, &batch.files[1].input.id);
            let raw_inode = std::fs::metadata(&staged_raw)?.ino();
            assert_eq!(std::fs::read(&staged_heif)?, b"heifdata");
            if !replace_raw_before_match && include_heif {
                assert!(
                    batch
                        .files
                        .iter()
                        .all(|f| f.skipped && f.duplicate_path.as_deref() == raw.to_str())
                );
                std::fs::write(&heif, b"replaced")?;
                let error = execute_finish(jobs, store, "lib", &batch.id, None).unwrap_err();
                assert_eq!(error.downcast_ref::<StoreError>().unwrap().status, 409);
                assert_eq!(std::fs::read(staged_raw)?, b"original");
                assert_eq!(std::fs::read(staged_heif)?, b"heifdata");
                assert_eq!(std::fs::read(heif)?, b"replaced");
            } else {
                assert!(
                    batch
                        .files
                        .iter()
                        .all(|f| !f.skipped && f.duplicate_path.is_none())
                );
                execute_finish(jobs, store, "lib", &batch.id, None)?;
                assert_eq!(
                    std::fs::metadata(target.join("photo.CR3"))?.ino(),
                    raw_inode
                );
                assert_eq!(std::fs::read(target.join("photo.CR3"))?, b"original");
                assert_eq!(std::fs::read(target.join("photo.HEIC"))?, b"heifdata");
                assert_eq!(
                    std::fs::read(raw)?,
                    if replace_raw_before_match {
                        b"replaced"
                    } else {
                        b"original"
                    }
                );
            }
        }
        Ok(())
    }

    #[test]
    fn duplicate_cleanup_preserves_replacement_at_staging_path() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path())?;
        jobs.add_folder("lib", ".")?;
        let existing = jobs.root().join("existing.CR3");
        std::fs::write(&existing, b"original")?;
        let store = fixture_catalog(&jobs);
        fixture_original(&store, &existing);
        let input = structure_input(jobs.root(), &["incoming.CR3"], true);
        let mut batch = prepare(&jobs, "lib", input)?;
        stage_fixture(&mut batch, 0, b"original")?;
        let staged = staging(jobs.root(), &batch.id, &batch.files[0].input.id);
        let replacement = jobs.root().join("replacement");
        std::fs::write(&replacement, b"my bytes")?;
        std::fs::rename(replacement, &staged)?;
        assert!(finish_fixture(&jobs, &store, &mut batch).is_err());
        assert_eq!(std::fs::read(&staged)?, b"my bytes");
        assert_eq!(std::fs::read(existing)?, b"original");
        Ok(())
    }

    #[test]
    fn optional_deduplication_keeps_groups_together_and_preserves_sidecars() {
        use sha2::{Digest, Sha256};
        for (enabled, existing_sidecar, include_heif, expected, skipped) in [
            (false, None, false, "IMG (1).CR3", vec![false]),
            (true, None, false, "IMG.CR3", vec![true]),
            (
                true,
                Some(b"sidecar".as_slice()),
                true,
                "IMG.CR3",
                vec![true, false, true],
            ),
            (true, None, true, "IMG.CR3", vec![true, false, false]),
            (
                true,
                Some(b"changed".as_slice()),
                true,
                "IMG (1).CR3",
                vec![false, false, false],
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("photos");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("IMG.CR3"), b"original").unwrap();
            if let Some(data) = existing_sidecar {
                std::fs::write(root.join("IMG.xmp"), data).unwrap();
            }
            let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), &root).unwrap();
            jobs.add_folder("lib", ".").unwrap();
            let store = fixture_catalog(&jobs);
            let id = fixture_original(&store, &jobs.root().join("IMG.CR3"));
            if let Some(data) = existing_sidecar {
                crate::physical_files::publish(
                    &store.lock().unwrap(),
                    "lib",
                    &id,
                    jobs.root().join("IMG.xmp").to_str().unwrap(),
                    &crate::media::hex(Sha256::digest(data)),
                    "sidecar",
                    false,
                )
                .unwrap();
            }
            let mut contents = vec![("IMG.CR3", b"original".as_slice())];
            if include_heif {
                contents.extend([
                    ("IMG.heic", b"heif".as_slice()),
                    ("IMG.xmp", b"sidecar".as_slice()),
                ]);
            }
            let files = contents
                .iter()
                .map(|(name, data)| InputFile {
                    id: uuid::Uuid::new_v4().to_string(),
                    relative_path: format!("card/{name}"),
                    size: data.len() as u64,
                    sha256: enabled.then(|| crate::media::hex(Sha256::digest(data))),
                })
                .collect();
            let input = Prepare {
                id: uuid::Uuid::new_v4().to_string(),
                target_path: jobs.root().to_string_lossy().into(),
                deduplicate: enabled,
                preserve_structure: false,
                files,
            };
            let batch = prepare(&jobs, "lib", input.clone()).unwrap();
            assert!(batch.files.iter().all(|f| !f.skipped && !f.matched));
            let bytes = contents.iter().map(|(_, data)| *data).collect::<Vec<_>>();
            let batch = stage_and_finish(&jobs, batch, &bytes).unwrap();
            let resumed = execute_finish(&jobs, &store, "lib", &batch.id, None).unwrap();
            assert_eq!(resumed["job"]["id"], batch.job_id.as_deref().unwrap());
            assert_eq!(batch.files[0].file_name, expected);
            assert_eq!(
                batch
                    .files
                    .iter()
                    .map(|file| file.skipped)
                    .collect::<Vec<_>>(),
                skipped
            );
            assert_eq!(
                prepare(&jobs, "lib", input).unwrap().files[0].file_name,
                expected
            );
            assert_eq!(std::fs::read(root.join("IMG.CR3")).unwrap(), b"original");
            if let Some(data) = existing_sidecar {
                assert_eq!(std::fs::read(root.join("IMG.xmp")).unwrap(), data);
            }
        }
    }
    #[test]
    fn deduplication_rejects_duplicate_suffixes_before_assigning_existing_file() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::open(&dir.path().join("jobs.sqlite"), dir.path()).unwrap();
        jobs.add_folder("lib", ".").unwrap();
        std::fs::write(dir.path().join("IMG.CR3"), b"original").unwrap();
        let files = ["card/IMG.CR3", "card/img.cr3"]
            .iter()
            .map(|name| InputFile {
                id: uuid::Uuid::new_v4().to_string(),
                relative_path: (*name).into(),
                size: 8,
                sha256: Some(crate::media::hex(Sha256::digest(b"original"))),
            })
            .collect();
        let error = prepare(
            &jobs,
            "lib",
            Prepare {
                id: uuid::Uuid::new_v4().to_string(),
                target_path: jobs.root().to_string_lossy().into(),
                deduplicate: true,
                preserve_structure: false,
                files,
            },
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("duplicate filenames"),
            "{error:#}"
        );
    }
}
