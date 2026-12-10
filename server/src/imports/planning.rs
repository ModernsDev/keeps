use super::*;
use std::path::PathBuf;

type Entry = (InputFile, String, String);

pub(super) fn needs_plan(batch: &Batch, file: &File) -> bool {
    file.awaiting_plan || (batch.deduplicate && !file.matched && !file.published)
}

pub(super) fn group_suffixes(entries: &[Entry]) -> Result<Vec<String>> {
    ensure!(
        entries.iter().any(|(_, _, suffix)| !is_sidecar(suffix)),
        invalid("XMP must accompany a photo or video file with the same source stem")
    );
    let mut seen = HashSet::new();
    let mut suffixes = Vec::new();
    for (_, _, suffix) in entries {
        let normalized = if suffix.eq_ignore_ascii_case(".xmp") {
            ".xmp".to_owned()
        } else if is_sidecar(suffix) {
            let original = &suffix[..suffix.len() - 4];
            let (_, _, ext) = entries
                .iter()
                .find(|(_, _, ext)| ext.eq_ignore_ascii_case(original))
                .ok_or_else(|| invalid("appended XMP must accompany its matching original"))?;
            format!("{ext}.xmp")
        } else {
            suffix.clone()
        };
        ensure!(
            seen.insert(normalized.to_lowercase()),
            invalid("case-insensitive duplicate filenames within source group")
        );
        suffixes.push(normalized);
    }
    Ok(suffixes)
}

fn is_sidecar(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".xmp")
}

#[derive(Default)]
struct Names {
    occupied: HashSet<String>,
    stems: HashSet<String>,
    pending: HashSet<String>,
}

impl Names {
    fn insert(&mut self, name: &str, pending: bool) {
        let name = name.to_lowercase();
        self.stems.insert(destination_stem(&name));
        if pending {
            self.pending.insert(name.clone());
        }
        self.occupied.insert(name);
    }

    fn plan_files(
        &self,
        group: &ValidatedGroup,
        existing: &ExistingGroups<'_>,
    ) -> Result<Vec<(String, bool)>> {
        let entries = &group.entries;
        let suffixes = &group.suffixes;
        if let Some(matches) =
            matching_existing_group(entries, suffixes, &self.pending, &self.occupied, existing)
        {
            return Ok(matches);
        }
        let stem = &group.stem;
        let mut number = 0;
        loop {
            let stem = if number == 0 {
                stem.clone()
            } else {
                format!("{stem} ({number})")
            };
            number += 1;
            if self.stems.contains(&stem.to_lowercase()) {
                continue;
            }
            let names: Vec<_> = suffixes
                .iter()
                .map(|suffix| (format!("{stem}{suffix}"), false))
                .collect();
            ensure!(
                names.iter().all(|(name, _)| name.len() <= 255),
                invalid("destination filename exceeds 255 bytes")
            );
            if names
                .iter()
                .all(|(name, _)| !self.occupied.contains(&name.to_lowercase()))
            {
                return Ok(names);
            }
        }
    }
}

fn reservations(jobs: &Jobs, current: &Batch) -> Result<BTreeMap<PathBuf, Names>> {
    let db = jobs.db.lock().unwrap();
    let mut stmt = db.prepare("SELECT manifest FROM imports")?;
    let mut names = BTreeMap::<PathBuf, Names>::new();
    for raw in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let batch: Batch = serde_json::from_str(&raw?)?;
        for file in &batch.files {
            if file.awaiting_plan
                || file.duplicate_path.is_some()
                || (batch.id == current.id && needs_plan(&batch, file))
            {
                continue;
            }
            let path = FsPath::new(&batch.target_path).join(&file.file_name);
            let dir = path.parent().context("reserved parent")?.to_owned();
            let name = path
                .file_name()
                .context("reserved filename")?
                .to_string_lossy();
            names.entry(dir).or_default().insert(&name, !file.published);
        }
    }
    Ok(names)
}

fn group_identity(batch: &Batch, indices: &[usize]) -> Result<Option<uuid::Uuid>> {
    let mut identity = None;
    let mut first_path = "";
    for file in indices
        .iter()
        .map(|i| &batch.files[*i])
        .filter(|f| is_sidecar(&f.input.relative_path))
    {
        let tags = Value::Object(file.source_identity_tags.clone());
        let source = crate::media::source_identity(&tags);
        let Some(value) = source["photoID"].as_str() else {
            continue;
        };
        let id = uuid::Uuid::parse_str(value)?;
        ensure!(
            identity.is_none_or(|first| first == id),
            conflict(format!(
                "这组照片的 XMP 含有不同的照片身份，请核对后重试：{}、{}",
                first_path, file.input.relative_path
            ))
        );
        identity = Some(id);
        first_path = &file.input.relative_path;
    }
    Ok(identity)
}

type Groups = BTreeMap<String, Vec<usize>>;
fn unplanned_groups(batch: &Batch) -> Result<BTreeMap<PathBuf, Groups>> {
    let mut directories = BTreeMap::<PathBuf, Groups>::new();
    for (index, file) in batch
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| needs_plan(batch, f))
    {
        let (key, _, _) = group(&file.input)?;
        let parent = if batch.preserve_structure {
            FsPath::new(&file.input.relative_path)
                .parent()
                .context("source parent")?
        } else {
            FsPath::new("")
        };
        directories
            .entry(parent.into())
            .or_default()
            .entry(key)
            .or_default()
            .push(index);
    }
    Ok(directories)
}

struct DirectoryPlan<'a> {
    jobs: &'a Jobs,
    store: &'a Store,
    library: &'a str,
    path: &'a FsPath,
    parent: &'a FsPath,
    names: &'a mut Names,
    existing: ExistingGroups<'a>,
}

fn verified_inputs(batch: &Batch, indices: &[usize]) -> Result<Vec<InputFile>> {
    indices
        .iter()
        .map(|&index| {
            let file = &batch.files[index];
            let mut input = file.input.clone();
            input.sha256 = file.received_sha256.clone();
            ensure!(
                !batch.deduplicate || input.sha256.is_some(),
                conflict(format!("缺少上传校验摘要：{}", input.relative_path))
            );
            Ok(input)
        })
        .collect()
}

struct ValidatedGroup {
    indices: Vec<usize>,
    entries: Vec<Entry>,
    suffixes: Vec<String>,
    photo_id: Option<uuid::Uuid>,
    stem: String,
}

impl ValidatedGroup {
    fn new(batch: &Batch, indices: Vec<usize>) -> Result<Self> {
        let entries = verified_inputs(batch, &indices)?
            .into_iter()
            .map(|input| {
                let (_, stem, suffix) = group(&input)?;
                Ok((input, stem, suffix))
            })
            .collect::<Result<Vec<_>>>()?;
        let suffixes = group_suffixes(&entries)?;
        let (_, stem, _) = entries
            .iter()
            .find(|(_, _, ext)| !is_sidecar(ext))
            .context("missing import original")?;
        ensure!(
            suffixes
                .iter()
                .all(|suffix| stem.len() + suffix.len() <= 255),
            invalid("destination filename exceeds 255 bytes")
        );
        let photo_id = group_identity(batch, &indices)?;
        let files: BTreeMap<PathBuf, &File> = indices
            .iter()
            .zip(&suffixes)
            .map(|(i, suffix)| (PathBuf::from(format!("{stem}{suffix}")), &batch.files[*i]))
            .collect();
        let mut root = photo_id.map(|id| id.to_string());
        for (name, file) in files
            .iter()
            .filter(|(_, f)| !is_sidecar(&f.input.relative_path))
        {
            let identity =
                import_file_identity(file, name, |candidate| files.get(candidate).copied());
            let Some(id) = identity["photoID"].as_str() else {
                continue;
            };
            ensure!(
                root.as_deref().is_none_or(|previous| previous == id),
                conflict(format!(
                    "同一导入组包含不同的照片身份，请先核对：{}",
                    file.input.relative_path
                ))
            );
            root = Some(id.to_owned());
        }
        let stem = stem.clone();
        Ok(Self {
            indices,
            entries,
            suffixes,
            photo_id,
            stem,
        })
    }

    fn check_claims(
        &self,
        query: &mut rusqlite::Statement<'_>,
        library: &str,
        batch: &str,
    ) -> Result<()> {
        let id = self.photo_id.map(|id| id.to_string());
        let keys = self
            .entries
            .iter()
            .filter(|(_, _, suffix)| !is_sidecar(suffix))
            .filter_map(|(file, _, _)| file.sha256.as_deref().map(|v| ("sha256", v)))
            .chain(id.as_deref().map(|v| ("photo_id", v)));
        for (kind, value) in keys {
            let taken: bool =
                query.query_row(params![library, kind, value, batch], |row| row.get(0))?;
            ensure!(
                !taken,
                conflict("已有导入任务正在处理同一张照片，请在该任务完成后重试")
            );
        }
        Ok(())
    }
}

impl DirectoryPlan<'_> {
    fn match_group(&mut self, batch: &mut Batch, group: &ValidatedGroup) -> Result<()> {
        let entries = &group.entries;
        let id = if batch.deduplicate {
            group.photo_id
        } else {
            None
        };
        let duplicate = if batch.deduplicate {
            let inputs: Vec<_> = entries.iter().map(|(input, _, _)| input.clone()).collect();
            cross_directory_duplicate(self.jobs, self.store, self.library, self.path, &inputs, id)?
        } else {
            DuplicateCheck::default()
        };
        let names = if duplicate.path.is_some() {
            entries
                .iter()
                .map(|(input, _, _)| (input.relative_path.clone(), true))
                .collect()
        } else {
            self.names.plan_files(group, &self.existing)?
        };
        for (index, (name, skipped)) in group.indices.iter().zip(names) {
            let file = &mut batch.files[*index];
            if duplicate.path.is_none() {
                if skipped {
                    verify_existing(self.jobs, self.library, &self.path.join(&name), file)?;
                }
                self.names.insert(&name, !skipped);
                file.file_name = self.parent.join(&name).to_string_lossy().into_owned();
            }
            file.duplicate_path = duplicate.path.clone();
            file.unverified_duplicate_assets = duplicate.unverified_assets.clone();
            file.matched_photo_id = id.map(|id| id.to_string());
            file.matched = batch.deduplicate;
            file.awaiting_plan = false;
            file.skipped = skipped;
            file.published = skipped;
            file.publication_pending = !skipped;
        }
        Ok(())
    }
}

fn checkpoint(
    jobs: &Jobs,
    library: &str,
    batch: &Batch,
    groups: &mut Vec<(String, Vec<usize>)>,
) -> Result<()> {
    if groups.is_empty() {
        return Ok(());
    }
    let mut db = jobs.db.lock().unwrap();
    let tx = db.transaction()?;
    for (key, indices) in groups.iter().filter(|_| batch.deduplicate) {
        claim_group(&tx, library, batch, key, indices)?;
    }
    save(&tx, library, batch)?;
    tx.commit()?;
    groups.clear();
    Ok(())
}

fn claim_group(
    tx: &rusqlite::Transaction,
    library: &str,
    batch: &Batch,
    key: &str,
    indices: &[usize],
) -> Result<()> {
    let originals = indices
        .iter()
        .map(|i| &batch.files[*i])
        .filter(|f| !f.skipped && !is_sidecar(&f.input.relative_path));
    if let Some(file) = originals.clone().next()
        && let Some(id) = &file.matched_photo_id
    {
        reserve_import_match(tx, library, batch, key, "photo_id", id, file)?;
    }
    for file in originals {
        let digest = file
            .received_sha256
            .as_deref()
            .context("missing verified digest")?;
        reserve_import_match(tx, library, batch, key, "sha256", digest, file)?;
    }
    Ok(())
}

fn recheck_duplicates(
    jobs: &Jobs,
    store: &Store,
    library: &str,
    batch: &Batch,
    root: &FsPath,
) -> Result<()> {
    let mut groups = Groups::new();
    for (i, file) in batch
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.duplicate_path.is_some())
    {
        groups.entry(group(&file.input)?.0).or_default().push(i);
    }
    for indices in groups.into_values() {
        if indices
            .iter()
            .all(|i| batch.files[*i].digest_stamp.is_none())
        {
            continue;
        }
        let inputs = verified_inputs(batch, &indices)?;
        let first = &batch.files[indices[0]];
        let parent = if batch.preserve_structure {
            FsPath::new(&first.input.relative_path)
                .parent()
                .context("source parent")?
        } else {
            FsPath::new("")
        };
        let duplicate = cross_directory_duplicate(
            jobs,
            store,
            library,
            &root.join(parent),
            &inputs,
            group_identity(batch, &indices)?,
        )?;
        ensure!(
            duplicate.path == first.duplicate_path,
            conflict(format!(
                "已匹配的重复照片发生变化，请核对：{}",
                first.input.relative_path
            ))
        );
    }
    Ok(())
}

pub(super) fn remove_skipped_staging(
    jobs: &Jobs,
    store: &Store,
    library: &str,
    batch: &Batch,
    root: &FsPath,
) -> Result<()> {
    recheck_duplicates(jobs, store, library, batch, root)?;
    let mut staged = batch
        .files
        .iter()
        .filter(|f| f.skipped)
        .filter_map(|file| Some((file, file.digest_stamp.as_ref()?)))
        .peekable();
    if staged.peek().is_none() {
        return Ok(());
    }
    for (file, receipt) in staged {
        let path = staging(root, &batch.id, &file.input.id);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            result => {
                result.with_context(|| format!("检查暂存文件 {}", path.display()))?;
            }
        }
        ensure!(
            DigestStamp::read(&path)? == *receipt,
            conflict(format!("暂存文件已变更，已保留：{}", path.display()))
        );
        std::fs::remove_file(&path).with_context(|| format!("清理暂存链接 {}", path.display()))?;
    }
    sync_staging_directory(root)
}

type ValidatedDirectories = BTreeMap<PathBuf, BTreeMap<String, ValidatedGroup>>;

fn validate_groups(root: &FsPath, batch: &Batch) -> Result<ValidatedDirectories> {
    let mut directories = ValidatedDirectories::new();
    for (parent, groups) in unplanned_groups(batch)? {
        import_directory(root, &parent, false)?;
        let validated = directories.entry(parent).or_default();
        for (key, indices) in groups {
            let group =
                ValidatedGroup::new(batch, indices).with_context(|| format!("校验导入组 {key}"))?;
            validated.insert(key, group);
        }
    }
    Ok(directories)
}

fn check_active_claims(
    jobs: &Jobs,
    library: &str,
    batch: &str,
    directories: &ValidatedDirectories,
) -> Result<()> {
    let db = jobs.db.lock().unwrap();
    let mut query = db.prepare("SELECT EXISTS(SELECT 1 FROM import_match_claims WHERE library_id=? AND kind=? AND value=? AND batch_id<>?)")?;
    for group in directories.values().flat_map(|groups| groups.values()) {
        group.check_claims(&mut query, library, batch)?;
    }
    Ok(())
}

pub(super) fn plan_batch(
    jobs: &Jobs,
    store: &Store,
    library: &str,
    root: &FsPath,
    batch: &mut Batch,
) -> Result<()> {
    let directories = validate_groups(root, batch)?;
    if directories.is_empty() {
        return reserve_compute(store, library, batch, None);
    }
    if batch.deduplicate {
        check_active_claims(jobs, library, &batch.id, &directories)?;
    }
    let mut reserved = reservations(jobs, batch)?;
    let mut pending = Vec::new();
    for (parent, groups) in directories {
        let directory = root.join(&parent);
        let existing = destination_files(&store.read()?, library, &directory)?;
        let names = reserved.entry(directory.clone()).or_default();
        for file in &existing {
            names.insert(&file.name, false);
        }
        let mut plan = DirectoryPlan {
            jobs,
            store,
            library,
            path: &directory,
            parent: &parent,
            names,
            existing: if batch.deduplicate {
                existing_groups(&existing)
            } else {
                BTreeMap::new()
            },
        };
        for (key, group) in groups {
            plan.match_group(batch, &group)
                .with_context(|| format!("规划导入组 {key}"))?;
            pending.push((key, group.indices));
            if pending.len() == 32 {
                checkpoint(jobs, library, batch, &mut pending)?;
            }
        }
    }
    checkpoint(jobs, library, batch, &mut pending)?;
    reserve_compute(store, library, batch, None)
}

pub(super) fn verify_existing(
    jobs: &Jobs,
    library: &str,
    path: &FsPath,
    file: &File,
) -> Result<()> {
    let stamp = DigestStamp::read(path)
        .map_err(|e| conflict(format!("已登记文件不可用：{}：{e:#}", path.display())))?;
    ensure!(
        stamp.size == file.input.size
            && Some(file_digest(jobs, library, path)?) == file.received_sha256,
        conflict(format!("已登记文件的内容发生变化：{}", path.display()))
    );
    Ok(())
}

pub(super) fn probe_staged_files(
    jobs: &Jobs,
    library: &str,
    root: &FsPath,
    batch: &mut Batch,
) -> Result<()> {
    if !batch.files.iter().any(|f| f.identity_pending) {
        return Ok(());
    }
    // The metadata readers select a decoder by extension. Private symlinks keep staging inodes and their digest stamps intact.
    let probes = tempfile::tempdir().context("create import metadata probe directory")?;
    for file in batch.files.iter_mut().filter(|f| f.identity_pending) {
        let staged = staging(root, &batch.id, &file.input.id);
        let ext = FsPath::new(&file.input.relative_path)
            .extension()
            .context("import extension")?;
        let probe = probes.path().join(&file.input.id).with_extension(ext);
        let stamp = DigestStamp::read(&staged)?;
        let receipt = file
            .digest_stamp
            .as_ref()
            .context("missing staging receipt")?;
        ensure!(
            receipt == &stamp,
            conflict(format!(
                "已校验的暂存文件发生变化：{}",
                file.input.relative_path
            ))
        );
        std::os::unix::fs::symlink(&staged, &probe)?;
        file.source_identity_tags = match crate::native_metadata::import_identity_tags(&probe) {
            Ok(tags) => tags,
            Err(e) if !is_sidecar(&file.input.relative_path) => {
                tracing::debug!(path=file.input.relative_path, error=%format!("{e:#}"), "Import source identity probe could not decode media");
                Default::default()
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("读取导入 XMP：{}", file.input.relative_path));
            }
        };
        file.identity_pending = false;
    }
    save(&jobs.db.lock().unwrap(), library, batch)
}
