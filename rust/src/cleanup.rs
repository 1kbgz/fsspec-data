//! Retention-based removal of abandoned parts in occupied manifest generations.
//!
//! Published history is never pruned. Keep the collector alive between sweeps;
//! restarting it resets retention. The table namespace must be exclusively managed
//! by protocol-compliant writers, with immutable manifests and part keys.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime};

use fsspec_rs::{ErrorKind, FileInfo, OperationError};
use serde::Serialize;

use crate::manifest::{
    bounded_read, identifier, join, part_generation, Checksum, Manifest, ManifestReader,
    ReadLimits, Selection, MAX_MANIFEST_BYTES,
};
use crate::SharedFileSystem;

type Result<T> = std::result::Result<T, OperationError>;

/// Bounds on history, retained keys, and entries returned across directory listings.
/// The filesystem may allocate a complete listing before these limits are checked.
#[derive(Clone, Copy, Debug)]
pub struct CleanupLimits {
    pub max_manifest_bytes: usize,
    pub max_generations: usize,
    pub max_entries: usize,
}

impl Default for CleanupLimits {
    fn default() -> Self {
        Self {
            max_manifest_bytes: MAX_MANIFEST_BYTES,
            max_generations: 256,
            max_entries: 100_000,
        }
    }
}

/// Relative keys eligible for deletion and keys successfully removed this sweep.
#[derive(Debug, Serialize)]
pub struct CleanupReport {
    pub generation: Option<u64>,
    pub pending: usize,
    pub eligible: Vec<String>,
    pub deleted: Vec<String>,
}

struct Observation {
    since: Instant,
    size: u64,
    modified: Option<SystemTime>,
}

struct ZarrPublication {
    id: String,
    verified_index: bool,
}

pub struct OrphanCollector {
    fs: SharedFileSystem,
    root: String,
    retention: Duration,
    limits: CleanupLimits,
    namespace: Option<String>,
    observed: BTreeMap<String, Observation>,
}

fn error(kind: ErrorKind, message: &str) -> OperationError {
    OperationError::Detailed {
        kind,
        message: message.into(),
        retry_safe: false,
    }
}

impl OrphanCollector {
    pub fn new(
        fs: SharedFileSystem,
        root: impl Into<String>,
        retention: Duration,
        limits: CleanupLimits,
    ) -> Result<Self> {
        if retention.is_zero()
            || limits.max_manifest_bytes == 0
            || limits.max_manifest_bytes > MAX_MANIFEST_BYTES
            || limits.max_generations == 0
            || limits.max_entries == 0
        {
            return Err(error(
                ErrorKind::Invalid,
                "invalid cleanup limits or retention",
            ));
        }
        let root = root.into();
        let root = if fs.sep() == "\\" {
            root.replace('\\', "/")
        } else {
            root
        };
        Ok(Self {
            fs,
            root,
            retention,
            limits,
            namespace: None,
            observed: BTreeMap::new(),
        })
    }

    /// Validate all history through a published boundary, then observe or delete
    /// unreferenced files in occupied generations. Dry runs also track retention.
    /// No manifests or directories are created or removed. Errors before deletion
    /// leave storage untouched; a deletion error may follow successful deletions.
    /// Repeating the sweep is safe after either kind of error.
    pub fn collect(&mut self, dry_run: bool) -> Result<CleanupReport> {
        self.collect_with_clock(dry_run, Instant::now)
    }

    fn collect_with_clock(
        &mut self,
        dry_run: bool,
        clock: impl FnOnce() -> Instant,
    ) -> Result<CleanupReport> {
        let result = self.sweep(dry_run, clock);
        if result.is_err() {
            // Missing observations or failed validation must not advance retention.
            self.observed.clear();
        }
        result
    }

    fn sweep(&mut self, dry_run: bool, clock: impl FnOnce() -> Instant) -> Result<CleanupReport> {
        let reader = ManifestReader::new(
            self.fs.clone(),
            &self.root,
            ReadLimits {
                max_manifest_bytes: self.limits.max_manifest_bytes,
                ..ReadLimits::default()
            },
        )?;
        let snapshot = match reader.read(Selection::Latest) {
            Ok(snapshot) => snapshot,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.observed.clear();
                return Ok(CleanupReport {
                    generation: None,
                    pending: 0,
                    eligible: vec![],
                    deleted: vec![],
                });
            }
            Err(e) => return Err(e),
        };
        let boundary = snapshot.manifest().generation;
        if boundary >= self.limits.max_generations as u64 {
            return Err(error(ErrorKind::Invalid, "cleanup history limit exceeded"));
        }
        let mut protected = BTreeSet::new();
        let mut winners = Vec::new();
        let mut parent: Option<(Manifest, Checksum)> = None;
        for generation in 0..=boundary {
            let bytes = bounded_read(
                &self.fs,
                &join(
                    &self.root,
                    &format!("manifests/{generation:020}/manifest.json"),
                ),
                self.limits.max_manifest_bytes,
            )?;
            if bytes.len() > self.limits.max_manifest_bytes {
                return Err(error(
                    ErrorKind::Invalid,
                    "manifest exceeds cleanup byte limit",
                ));
            }
            let manifest = Manifest::decode(&bytes)?;
            let checksum = Checksum::of(&bytes);
            if manifest.generation != generation {
                return Err(error(
                    ErrorKind::Corrupt,
                    "manifest stored at wrong generation",
                ));
            }
            if let Some((previous, checksum)) = &parent {
                if manifest.parent.as_ref().map(|p| p.sha256) != Some(*checksum) {
                    return Err(error(ErrorKind::Corrupt, "parent SHA-256 mismatch"));
                }
                manifest.validate_parent(previous)?;
            }
            for key in manifest
                .parts
                .iter()
                .map(|p| p.key.clone())
                .chain(std::iter::once(format!(
                    "parts/{generation:020}/{}/candidate",
                    manifest.publication_id
                )))
            {
                protected.insert(key);
                if protected.len() > self.limits.max_entries {
                    return Err(error(
                        ErrorKind::Invalid,
                        "cleanup reference limit exceeded",
                    ));
                }
            }
            let zarr = !manifest.deleted
                && self.fs.protocol().contains(&"s3")
                && manifest
                    .schema
                    .metadata()
                    .contains_key("fsspec_data.growing_zarr.v1");
            let winner = if zarr {
                let verified_index =
                    self.protect_zarr_index(&manifest.publication_id, &winners, &mut protected)?;
                Some(ZarrPublication {
                    id: manifest.publication_id.clone(),
                    verified_index,
                })
            } else {
                None
            };
            winners.push(winner);
            parent = Some((manifest, checksum));
        }
        if parent.as_ref().map(|p| p.1) != Some(snapshot.checksum()) {
            return Err(error(
                ErrorKind::Corrupt,
                "published manifest changed during cleanup",
            ));
        }
        let namespace = &snapshot.manifest().namespace_id;
        if self.namespace.as_ref() != Some(namespace) {
            self.observed.clear();
            self.namespace = Some(namespace.clone());
        }

        // List only the fixed protocol layout, never recursively follow arbitrary paths.
        let mut remaining = self.limits.max_entries;
        let mut files = BTreeMap::new();
        for directory in self.list("parts", &mut remaining)? {
            let Some(number) = self.child_name(&directory, "parts") else {
                continue;
            };
            if !directory.is_dir()
                || number.len() != 20
                || !number.bytes().all(|b| b.is_ascii_digit())
            {
                continue;
            }
            let Ok(generation) = number.parse::<u64>() else {
                continue;
            };
            if generation > boundary {
                continue;
            }
            let generation_key = format!("parts/{number}");
            for attempt in self.list(&generation_key, &mut remaining)? {
                let Some(id) = self.child_name(&attempt, &generation_key) else {
                    continue;
                };
                if !attempt.is_dir() || !identifier(id) {
                    continue;
                }
                let attempt_key = format!("{generation_key}/{id}");
                for file in self.list(&attempt_key, &mut remaining)? {
                    let Some(name) = self.child_name(&file, &attempt_key) else {
                        continue;
                    };
                    let key = format!("{attempt_key}/{name}");
                    if file.is_dir() && name == "zarr" {
                        if let Some(winner) = &winners[generation as usize] {
                            let losing = winner.id != id;
                            if losing || winner.verified_index {
                                for blob in self.list(&key, &mut remaining)? {
                                    if let Some(name) = self.child_name(&blob, &key) {
                                        let key = format!("{key}/{name}");
                                        if blob.is_file()
                                            && ((losing
                                                && matches!(name, "index" | "index.sha256"))
                                                || Checksum::try_from(name.to_owned()).is_ok())
                                            && !protected.contains(&key)
                                        {
                                            files.insert(key, blob);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if file.is_file() && part_generation(&key).is_ok() && !protected.contains(&key)
                    {
                        files.insert(key, file);
                    }
                }
            }
        }
        self.observed.retain(|key, _| files.contains_key(key));
        let mut report = CleanupReport {
            generation: Some(boundary),
            pending: 0,
            eligible: vec![],
            deleted: vec![],
        };
        let now = clock();
        for (key, file) in files {
            let observation = self.observed.entry(key.clone()).or_insert(Observation {
                since: now,
                size: file.size,
                modified: file.modified,
            });
            if observation.size != file.size || observation.modified != file.modified {
                *observation = Observation {
                    since: now,
                    size: file.size,
                    modified: file.modified,
                };
            }
            if now.duration_since(observation.since) >= self.retention {
                report.eligible.push(key);
            } else {
                report.pending += 1;
            }
        }
        if !dry_run {
            for key in &report.eligible {
                match self.fs.rm_file(&join(&self.root, key)) {
                    Ok(()) => report.deleted.push(key.clone()),
                    Err(e) => {
                        let e = OperationError::from(e);
                        if e.kind() != ErrorKind::NotFound {
                            return Err(e);
                        }
                    }
                }
                self.observed.remove(key);
            }
        }
        Ok(report)
    }

    /// Validate a published S3 index before listing candidates. Older writers supplied
    /// no independent checksum, so their winning attempt is never swept.
    fn protect_zarr_index(
        &self,
        publication: &str,
        history: &[Option<ZarrPublication>],
        protected: &mut BTreeSet<String>,
    ) -> Result<bool> {
        const INDEX_LIMIT: usize = 8 * 1024 * 1024;
        let generation = history.len();
        let owner = format!("parts/{generation:020}/{publication}/zarr");
        let read = |key: &str, limit| bounded_read(&self.fs, &join(&self.root, key), limit);
        let checksum = match read(&format!("{owner}/index.sha256"), 32) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let index = match read(&format!("{owner}/index"), INDEX_LIMIT) {
            Err(e) if e.kind() == ErrorKind::NotFound && checksum.is_none() => {
                read(&format!("zarr/indexes/{publication}"), INDEX_LIMIT)?
            }
            result => result?,
        };
        if index.len() > INDEX_LIMIT {
            return Err(error(
                ErrorKind::Invalid,
                "Zarr index exceeds cleanup byte limit",
            ));
        }
        if checksum
            .as_ref()
            .is_some_and(|bytes| bytes.as_slice() != Checksum::of(&index).0)
        {
            return Err(error(ErrorKind::Corrupt, "Zarr index SHA-256 mismatch"));
        }
        let invalid = || error(ErrorKind::Corrupt, "invalid published Zarr index");
        let paged = index.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'[');
        let mut metadata = (false, false);
        let mut previous = None;
        let mut protect_page = |bytes: &[u8],
                                bounds: Option<(&str, &str)>,
                                protected: &mut BTreeSet<String>|
         -> Result<()> {
            let entries: BTreeMap<String, (String, u64)> =
                serde_json::from_slice(bytes).map_err(|_| invalid())?;
            let first = entries.first_key_value().ok_or_else(invalid)?.0;
            if previous.as_ref().is_some_and(|last| first <= last) {
                return Err(invalid());
            }
            let last = entries.last_key_value().ok_or_else(invalid)?.0;
            if bounds.is_some_and(|(lo, hi)| lo != first || hi != last) {
                return Err(invalid());
            }
            previous = Some(last.clone());
            metadata.0 |= entries.contains_key("zarr.json");
            metadata.1 |= entries.contains_key("value/zarr.json");
            for (key, (reference, _size)) in entries {
                if key.split('/').any(|part| matches!(part, "" | "." | "..")) {
                    return Err(invalid());
                }
                let Some(blob) = zarr_blob_key(reference, publication, history)? else {
                    continue;
                };
                protected.insert(blob);
                if protected.len() > self.limits.max_entries {
                    return Err(error(
                        ErrorKind::Invalid,
                        "cleanup reference limit exceeded",
                    ));
                }
            }
            Ok(())
        };
        if paged {
            if checksum.is_none() {
                return Err(error(
                    ErrorKind::Corrupt,
                    "missing paged Zarr index checksum",
                ));
            }
            #[derive(serde::Deserialize)]
            #[serde(untagged)]
            enum Page {
                Digest(Checksum),
                Range(String, String, Checksum),
            }
            let pages: Vec<Page> = serde_json::from_slice(&index).map_err(|_| invalid())?;
            let ranged = matches!(pages.first(), Some(Page::Range(..)));
            for descriptor in &pages {
                let (digest, bounds) = match descriptor {
                    Page::Digest(digest) if !ranged => (*digest, None),
                    Page::Range(lo, hi, digest) if ranged => {
                        (*digest, Some((lo.as_str(), hi.as_str())))
                    }
                    _ => return Err(invalid()),
                };
                let key = format!("{owner}/{digest}");
                let page = read(&key, INDEX_LIMIT)?;
                if page.len() > INDEX_LIMIT || Checksum::of(&page) != digest {
                    return Err(error(ErrorKind::Corrupt, "invalid Zarr index page"));
                }
                protected.insert(key);
                if protected.len() > self.limits.max_entries {
                    return Err(error(
                        ErrorKind::Invalid,
                        "cleanup reference limit exceeded",
                    ));
                }
                protect_page(&page, bounds, protected)?;
            }
        } else {
            protect_page(&index, None, protected)?;
        }
        if metadata != (true, true) {
            return Err(invalid());
        }
        Ok(checksum.is_some())
    }

    fn normalize_listing_path(&self, path: &str) -> String {
        let path = self.fs.strip_protocol(path);
        if self.fs.sep() == "\\" {
            path.replace('\\', "/")
        } else {
            path
        }
    }

    fn child_name<'a>(&self, entry: &'a FileInfo, parent: &str) -> Option<&'a str> {
        child_name(
            entry,
            &self.normalize_listing_path(&join(&self.root, parent)),
        )
    }

    fn list(&self, key: &str, remaining: &mut usize) -> Result<Vec<FileInfo>> {
        let mut entries = match self.fs.ls(&join(&self.root, key), true) {
            Ok(entries) => entries,
            Err(e) => {
                let e = OperationError::from(e);
                return if e.kind() == ErrorKind::NotFound {
                    Ok(vec![])
                } else {
                    Err(e)
                };
            }
        };
        for entry in &mut entries {
            entry.name = self.normalize_listing_path(&entry.name);
        }
        *remaining = remaining
            .checked_sub(entries.len())
            .ok_or_else(|| error(ErrorKind::Invalid, "cleanup listing limit exceeded"))?;
        Ok(entries)
    }
}

fn zarr_blob_key(
    reference: String,
    publication: &str,
    history: &[Option<ZarrPublication>],
) -> Result<Option<String>> {
    let invalid = || error(ErrorKind::Corrupt, "invalid published Zarr blob reference");
    let Some((prefix, digest)) = reference.rsplit_once('/') else {
        Checksum::try_from(reference).map_err(|_| invalid())?;
        return Ok(None); // Legacy shared blob, outside the collector's namespace.
    };
    Checksum::try_from(digest.to_owned()).map_err(|_| invalid())?;
    let (number, id) = prefix.split_once('/').ok_or_else(invalid)?;
    let n: usize = number.parse().map_err(|_| invalid())?;
    let expected = if n == history.len() {
        Some(publication)
    } else {
        history
            .get(n)
            .and_then(Option::as_ref)
            .map(|p| p.id.as_str())
    };
    if number.len() != 20 || !number.bytes().all(|b| b.is_ascii_digit()) || Some(id) != expected {
        return Err(invalid());
    }
    Ok(Some(format!("parts/{prefix}/zarr/{digest}")))
}

fn child_name<'a>(entry: &'a FileInfo, parent: &str) -> Option<&'a str> {
    let name = entry.name.strip_prefix(parent)?.strip_prefix('/')?;
    // S3 directory names can include their trailing delimiter.
    let name = if entry.is_dir() {
        name.trim_end_matches('/')
    } else {
        name
    };
    (!name.is_empty() && !name.contains('/') && name != "." && name != "..").then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::{recover, FileDataSink, RecoveryAction, SinkOptions, WriteMode};
    use arrow::array::{ArrayRef, Int64Array, RecordBatch};
    use fsspec_rs::{
        FileSystem, FsError, FsFile, FsResult, IoCapabilities, MemoryFs, OpenMode, OpenOptions,
        WriteOptions, WriteResult,
    };
    use std::sync::{Arc, Mutex};

    struct Store {
        inner: MemoryFs,
        zarr: bool,
        root: String,
        delete_fail_after: Mutex<Option<usize>>,
        list_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        fail_listing: Mutex<bool>,
        bad_entries: Mutex<bool>,
        delete_disappears: Mutex<bool>,
    }
    impl Store {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: MemoryFs::new(),
                zarr: false,
                root: format!("/{}", uuid::Uuid::new_v4()),
                delete_fail_after: Mutex::new(None),
                list_hook: Mutex::new(None),
                fail_listing: Mutex::new(false),
                bad_entries: Mutex::new(false),
                delete_disappears: Mutex::new(false),
            })
        }
        fn writer(self: &Arc<Self>, mode: WriteMode) -> FileDataSink {
            let batch = RecordBatch::try_from_iter([(
                "value",
                Arc::new(Int64Array::from(vec![1])) as ArrayRef,
            )])
            .unwrap();
            let batch =
                if self.zarr {
                    let schema = batch.schema().as_ref().clone().with_metadata(
                        std::collections::HashMap::from([(
                            "fsspec_data.growing_zarr.v1".to_owned(),
                            "{}".to_owned(),
                        )]),
                    );
                    batch.with_schema(Arc::new(schema)).unwrap()
                } else {
                    batch
                };
            let mut writer = FileDataSink::open(
                self.clone(),
                &self.root,
                mode,
                batch.schema(),
                SinkOptions::default(),
            )
            .unwrap();
            writer
                .write_batch(writer.position(), &uuid::Uuid::new_v4().to_string(), &batch)
                .unwrap();
            writer.flush().unwrap();
            writer
        }
        fn collector(self: &Arc<Self>) -> OrphanCollector {
            OrphanCollector::new(
                self.clone(),
                &self.root,
                Duration::from_secs(60),
                CleanupLimits::default(),
            )
            .unwrap()
        }
        fn put(&self, key: &str, bytes: &[u8]) {
            self.inner
                .write(&join(&self.root, key), bytes, WriteOptions::default())
                .unwrap();
        }
        fn exists(&self, key: &str) -> bool {
            self.inner.info(&join(&self.root, key)).is_ok()
        }
    }
    impl FileSystem for Store {
        fn protocol(&self) -> &[&str] {
            if self.zarr {
                &["s3"]
            } else {
                &["memory"]
            }
        }
        fn io_capabilities(&self) -> IoCapabilities {
            self.inner.io_capabilities()
        }
        fn ls(&self, p: &str, detail: bool) -> FsResult<Vec<FileInfo>> {
            let hook = self.list_hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            if *self.fail_listing.lock().unwrap() {
                return Err(FsError::PermissionDenied(p.into()));
            }
            let mut entries = self.inner.ls(p, detail)?;
            if *self.bad_entries.lock().unwrap() {
                entries.push(FileInfo {
                    name: format!("{p}/../outside"),
                    size: 1,
                    file_type: fsspec_rs::FileType::Directory,
                    created: None,
                    modified: None,
                    extra: Default::default(),
                });
            }
            Ok(entries)
        }
        fn info(&self, p: &str) -> FsResult<FileInfo> {
            self.inner.info(p)
        }
        fn open(&self, p: &str, m: OpenMode, o: Option<OpenOptions>) -> FsResult<Box<dyn FsFile>> {
            self.inner.open(p, m, o)
        }
        fn mkdir(&self, p: &str, parents: bool) -> FsResult<()> {
            self.inner.mkdir(p, parents)
        }
        fn rmdir(&self, p: &str) -> FsResult<()> {
            self.inner.rmdir(p)
        }
        fn rm_file(&self, p: &str) -> FsResult<()> {
            if let Some(remaining) = self.delete_fail_after.lock().unwrap().as_mut() {
                if *remaining == 0 {
                    return Err(FsError::PermissionDenied(p.into()));
                }
                *remaining -= 1;
            }
            if *self.delete_disappears.lock().unwrap() {
                self.inner.rm_file(p)?;
                return Err(FsError::NotFound(p.into()));
            }
            self.inner.rm_file(p)
        }
        fn cp_file(&self, a: &str, b: &str) -> FsResult<()> {
            self.inner.cp_file(a, b)
        }
        fn write(&self, p: &str, b: &[u8], o: WriteOptions) -> Result<WriteResult> {
            self.inner.write(p, b, o)
        }
    }
    fn sweep(
        collector: &mut OrphanCollector,
        dry: bool,
        start: Instant,
        seconds: u64,
    ) -> CleanupReport {
        collector
            .collect_with_clock(dry, || start + Duration::from_secs(seconds))
            .unwrap()
    }

    #[test]
    fn invalid_published_zarr_indexes_stop_deletion_and_reset_retention() {
        let mut store = Store::new();
        Arc::get_mut(&mut store).unwrap().zarr = true;
        let mut writer = store.writer(WriteMode::Create);
        let publication = writer.recovery_token().publication_id;
        writer.commit().unwrap();
        let owner = format!("{:020}/{publication}", 0);
        let prefix = format!("parts/{owner}/zarr");
        let digest = Checksum::of(b"metadata");
        let reference = format!("{owner}/{digest}");
        let orphan = format!("{prefix}/{}", Checksum::of(b"orphan"));
        let index = serde_json::to_vec(&serde_json::json!({
            "zarr.json": [&reference, 8], "value/zarr.json": [&reference, 8]
        }))
        .unwrap();
        let key = format!("{prefix}/index");
        let seal = format!("{prefix}/index.sha256");
        let legacy_key = format!("zarr/indexes/{publication}");
        let mut c = store.collector();
        let start = Instant::now();
        store.put(&orphan, b"orphan");
        store.put(&format!("{prefix}/{digest}"), b"metadata");
        assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::NotFound);

        // Both older layouts keep the winning attempt when no checksum exists.
        store.put(&legacy_key, &index);
        assert_eq!(sweep(&mut c, false, start, 0).pending, 0);
        store.put(&key, &index);
        assert_eq!(sweep(&mut c, false, start, 60).pending, 0);

        store.put(&seal, &Checksum::of(&index).0);
        assert_eq!(sweep(&mut c, false, start, 60).pending, 1);
        store.inner.rm_file(&join(&store.root, &key)).unwrap();
        assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::NotFound);
        store.put(&key, &index);
        assert_eq!(sweep(&mut c, false, start, 120).pending, 1);

        // Syntactically valid JSON can still differ from the published bytes.
        store.put(&key, &[index.as_slice(), b" "].concat());
        assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::Corrupt);
        for bad in [
            b"broken".as_slice(),
            b"{}",
            br#"{"zarr.json":["../other",1],"value/zarr.json":["x",0]}"#,
        ] {
            store.put(&key, bad);
            store.put(&seal, &Checksum::of(bad).0);
            assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::Corrupt);
        }
        assert!(store.exists(&orphan));
        store.put(&key, &index);
        store.put(&seal, &Checksum::of(&index).0);
        assert_eq!(sweep(&mut c, false, start, 180).pending, 1);
        assert_eq!(sweep(&mut c, false, start, 240).deleted, vec![orphan]);
        assert!(store.exists(&format!("{prefix}/{digest}")));
        assert!(store.exists(&legacy_key) && store.exists(&key) && store.exists(&seal));
    }

    #[test]
    fn paged_zarr_index_protects_pages_and_stops_cleanup_on_damage() {
        let mut store = Store::new();
        Arc::get_mut(&mut store).unwrap().zarr = true;
        let mut writer = store.writer(WriteMode::Create);
        let publication = writer.recovery_token().publication_id;
        writer.commit().unwrap();
        let owner = format!("{:020}/{publication}", 0);
        let prefix = format!("parts/{owner}/zarr");
        let blob = Checksum::of(b"metadata");
        let reference = format!("{owner}/{blob}");
        let blob_key = format!("{prefix}/{blob}");
        store.put(&blob_key, b"metadata");
        let orphan = format!("{prefix}/{}", Checksum::of(b"orphan"));
        store.put(&orphan, b"orphan");
        let mut pages = Vec::new();
        for key in ["value/zarr.json", "zarr.json"] {
            let bytes = serde_json::to_vec(&serde_json::json!({key: [&reference, 8]})).unwrap();
            let digest = Checksum::of(&bytes);
            store.put(&format!("{prefix}/{digest}"), &bytes);
            pages.push(digest);
        }
        let publish = |pages: &[Checksum]| {
            let root = serde_json::to_vec(pages).unwrap();
            store.put(&format!("{prefix}/index"), &root);
            store.put(&format!("{prefix}/index.sha256"), &Checksum::of(&root).0);
        };
        publish(&pages);
        let mut c = store.collector();
        let start = Instant::now();
        assert_eq!(sweep(&mut c, false, start, 0).pending, 1);
        let second = format!("{prefix}/{}", pages[1]);
        let bytes = serde_json::to_vec(&serde_json::json!({"zarr.json": [&reference, 8]})).unwrap();
        store.put(&second, b"damaged");
        assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::Corrupt);
        store.inner.rm_file(&join(&store.root, &second)).unwrap();
        assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::NotFound);
        store.put(&second, &bytes);
        publish(&[pages[0], pages[0], pages[1]]);
        assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::Corrupt);
        let publish_ranges = |upper: &str| {
            let root = serde_json::to_vec(&serde_json::json!([
                ["value/zarr.json", upper, pages[0]],
                ["zarr.json", "zarr.json", pages[1]]
            ]))
            .unwrap();
            store.put(&format!("{prefix}/index"), &root);
            store.put(&format!("{prefix}/index.sha256"), &Checksum::of(&root).0);
        };
        publish_ranges("zarr.json");
        assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::Corrupt);
        publish_ranges("value/zarr.json");
        store.put(&second, b"damaged");
        assert_eq!(c.collect(false).unwrap_err().kind(), ErrorKind::Corrupt);
        assert!(store.exists(&orphan));
        store.put(&second, &bytes);
        assert_eq!(sweep(&mut c, false, start, 100).pending, 1);
        assert_eq!(sweep(&mut c, false, start, 200).deleted, vec![orphan]);
        assert!(store.exists(&blob_key) && store.exists(&second));
    }

    #[test]
    fn zarr_index_protects_inherited_blobs_and_enforces_limits() {
        let store = Store::new();
        let mut collector = store.collector();
        let past = "a".repeat(32);
        let current = "b".repeat(32);
        let digest = Checksum::of(b"metadata").to_string();
        let index = format!("parts/{:020}/{current}/zarr/index", 1);
        let history = [Some(ZarrPublication {
            id: past.clone(),
            verified_index: true,
        })];
        let read_index = |collector: &OrphanCollector, key: &str, reference: &str| {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "zarr.json": [&digest, 8],
                "value/zarr.json": [&digest, 8],
                key: [reference, 8]
            }))
            .unwrap();
            store.put(&index, &bytes);
            let mut protected = BTreeSet::new();
            collector.protect_zarr_index(&current, &history, &mut protected)?;
            Ok::<_, OperationError>(protected)
        };
        let inherited = format!("{:020}/{past}/{digest}", 0);
        let key = "value/c/0";
        assert_eq!(
            read_index(&collector, key, &inherited).unwrap(),
            BTreeSet::from([format!("parts/{:020}/{past}/zarr/{digest}", 0)])
        );
        for (key, reference) in [
            ("../outside", inherited.clone()),
            (key, format!("{:020}/{current}/{digest}", 0)),
            (key, format!("{:020}/{past}/{digest}", 2)),
        ] {
            assert_eq!(
                read_index(&collector, key, &reference).unwrap_err().kind(),
                ErrorKind::Corrupt
            );
        }
        collector.limits.max_entries = 1;
        let mut protected = BTreeSet::from(["previous-part".to_owned()]);
        read_index(&collector, key, &inherited).unwrap();
        assert_eq!(
            collector
                .protect_zarr_index(&current, &history, &mut protected)
                .unwrap_err()
                .kind(),
            ErrorKind::Invalid
        );
        store.put(&index, &vec![0; 8 * 1024 * 1024 + 1]);
        assert_eq!(
            collector
                .protect_zarr_index(&current, &history, &mut protected)
                .unwrap_err()
                .kind(),
            ErrorKind::Invalid
        );
    }

    #[test]
    fn retains_history_and_recovery_records_after_replacement_and_deletion() {
        let store = Store::new();
        let mut winner = store.writer(WriteMode::Create);
        let mut loser = store.writer(WriteMode::Create);
        winner.commit().unwrap();
        let token = loser.recovery_token();
        assert_eq!(loser.commit().unwrap_err().kind(), ErrorKind::Conflict);
        let candidate = bounded_read(
            &(store.clone() as SharedFileSystem),
            &join(
                &store.root,
                &format!(
                    "parts/{:020}/{}/candidate",
                    token.generation, token.publication_id
                ),
            ),
            MAX_MANIFEST_BYTES,
        )
        .unwrap();
        store.writer(WriteMode::Append).finish().unwrap();
        store.writer(WriteMode::Replace).finish().unwrap();
        let reader =
            ManifestReader::new(store.clone(), &store.root, ReadLimits::default()).unwrap();
        let snapshots: Vec<_> = (0..3)
            .map(|g| reader.read(Selection::Generation(g)).unwrap())
            .collect();
        let previous = snapshots.last().unwrap();
        let mut tombstone = previous.manifest().clone();
        tombstone.generation = 3;
        tombstone.parent = Some(crate::manifest::Parent {
            generation: 2,
            sha256: previous.checksum(),
        });
        tombstone.publication_id = "deletion".into();
        tombstone.table_id = "deleted-table".into();
        tombstone.kind = crate::manifest::PublicationKind::Delete;
        tombstone.deleted = true;
        tombstone.complete = false;
        tombstone.parts.clear();
        tombstone.receipts.clear();
        tombstone.num_rows = 0;
        tombstone.progress = 0;
        store.put(
            "manifests/00000000000000000003/manifest.json",
            &tombstone.encode().unwrap(),
        );
        let mut collector = store.collector();
        let start = Instant::now();
        let first = sweep(&mut collector, false, start, 0);
        assert_eq!(first.generation, Some(3));
        assert_eq!(first.pending, 2);
        assert!(first.deleted.is_empty());
        assert!(sweep(&mut collector, false, start, 59).eligible.is_empty());
        let dry = sweep(&mut collector, true, start, 60);
        assert_eq!(dry.eligible.len(), 2);
        assert!(dry.deleted.is_empty());
        assert!(dry.eligible.iter().all(|key| store.exists(key)));
        assert_eq!(
            sweep(&mut collector, false, start, 61).deleted,
            dry.eligible
        );
        // A request queued before cleanup still cannot replace the occupied manifest.
        assert_eq!(
            store
                .inner
                .write(
                    &join(&store.root, "manifests/00000000000000000000/manifest.json"),
                    &candidate,
                    WriteOptions {
                        condition: Some(fsspec_rs::Condition::Missing)
                    },
                )
                .unwrap_err()
                .kind(),
            ErrorKind::Conflict
        );
        for snapshot in snapshots {
            for index in 0..snapshot.manifest().parts.len() {
                snapshot.read_part(index).unwrap();
            }
            assert!(store.exists(&format!(
                "parts/{:020}/{}/candidate",
                snapshot.manifest().generation,
                snapshot.manifest().publication_id
            )));
        }
        assert_eq!(
            recover(
                store.clone(),
                &token,
                &SinkOptions::default(),
                RecoveryAction::Retry
            )
            .unwrap_err()
            .kind(),
            ErrorKind::Conflict
        );
        assert!(sweep(&mut collector, false, start, 120).eligible.is_empty());
    }

    #[test]
    fn open_generations_and_unpublished_tables_are_never_collected() {
        let store = Store::new();
        let mut winner = store.writer(WriteMode::Create);
        let mut collector = store.collector();
        let start = Instant::now();
        assert_eq!(sweep(&mut collector, false, start, 0).generation, None);
        winner.commit().unwrap();
        let _paused = store.writer(WriteMode::Append);
        assert_eq!(sweep(&mut collector, false, start, 100).pending, 0);
        assert!(sweep(&mut collector, false, start, 200).deleted.is_empty());
        store.writer(WriteMode::Append).commit().unwrap();
        assert_eq!(sweep(&mut collector, false, start, 201).pending, 1);
        assert_eq!(sweep(&mut collector, false, start, 261).deleted.len(), 1);
    }

    #[test]
    fn late_uploads_restarts_and_changed_metadata_restart_retention() {
        let store = Store::new();
        store.writer(WriteMode::Create).commit().unwrap();
        let key = "parts/00000000000000000000/loser/late.parquet";
        let mut collector = store.collector();
        let start = Instant::now();
        sweep(&mut collector, true, start, 0);
        store.put(key, b"late");
        assert_eq!(sweep(&mut collector, false, start, 60).pending, 1);
        collector = store.collector();
        assert_eq!(sweep(&mut collector, false, start, 120).pending, 1);
        store.put(key, b"recreated");
        assert_eq!(sweep(&mut collector, false, start, 180).pending, 1);
        assert_eq!(sweep(&mut collector, false, start, 240).deleted, vec![key]);
        store.put(key, b"retried upload");
        assert_eq!(sweep(&mut collector, false, start, 300).pending, 1);
    }

    #[test]
    fn publication_during_listing_keeps_new_parts_safe() {
        let store = Store::new();
        store.writer(WriteMode::Create).commit().unwrap();
        let key = "parts/00000000000000000000/loser/file.parquet";
        store.put(key, b"orphan");
        let mut collector = store.collector();
        let start = Instant::now();
        sweep(&mut collector, true, start, 0);
        let mut writer = store.writer(WriteMode::Append);
        *store.list_hook.lock().unwrap() = Some(Box::new(move || {
            writer.commit().unwrap();
        }));
        assert_eq!(sweep(&mut collector, false, start, 60).deleted, vec![key]);
        let snapshot = ManifestReader::new(store.clone(), &store.root, ReadLimits::default())
            .unwrap()
            .read(Selection::Latest)
            .unwrap();
        assert_eq!(snapshot.manifest().generation, 1);
        for index in 0..snapshot.manifest().parts.len() {
            snapshot.read_part(index).unwrap();
        }
    }

    #[test]
    fn invalid_history_listing_and_limits_prevent_deletions() {
        for failure in [
            "history",
            "listing",
            "entries",
            "list_entries",
            "generations",
            "bytes",
        ] {
            let store = Store::new();
            store.writer(WriteMode::Create).commit().unwrap();
            for _ in 0..6 {
                store.writer(WriteMode::Replace).commit().unwrap();
            }
            let key = "parts/00000000000000000000/loser/file.parquet";
            store.put(key, b"orphan");
            let mut collector = store.collector();
            let start = Instant::now();
            sweep(&mut collector, true, start, 0);
            match failure {
                "history" => store.put("manifests/00000000000000000002/manifest.json", b"corrupt"),
                "listing" => *store.fail_listing.lock().unwrap() = true,
                "entries" => collector.limits.max_entries = 1,
                "list_entries" => collector.limits.max_entries = 14,
                "generations" => collector.limits.max_generations = 1,
                "bytes" => collector.limits.max_manifest_bytes = 1,
                _ => unreachable!(),
            }
            assert!(
                collector
                    .collect_with_clock(false, || start + Duration::from_secs(60))
                    .is_err(),
                "{failure}"
            );
            assert!(store.exists(key));
            assert!(collector.observed.is_empty());
        }
    }

    #[test]
    fn escaped_listing_entries_and_already_deleted_orphans_are_safe() {
        let store = Store::new();
        store.writer(WriteMode::Create).commit().unwrap();
        let key = "parts/00000000000000000000/loser/file";
        store.put(key, b"orphan");
        *store.bad_entries.lock().unwrap() = true;
        let mut collector = store.collector();
        assert_eq!(collector.collect(true).unwrap().pending, 1);
        *store.delete_disappears.lock().unwrap() = true;
        let report = sweep(&mut collector, false, Instant::now(), 61);
        assert_eq!(report.eligible, [key]);
        assert!(report.deleted.is_empty());
        assert!(collector.observed.is_empty());
    }

    #[test]
    fn unprobed_history_corruption_prevents_deletion() {
        for failure in ["generation", "parent", "bytes"] {
            let store = Store::new();
            store.writer(WriteMode::Create).commit().unwrap();
            for _ in 0..15 {
                store.writer(WriteMode::Replace).commit().unwrap();
            }
            let key = "parts/00000000000000000000/loser/file";
            store.put(key, b"orphan");
            let mut collector = store.collector();
            let start = Instant::now();
            sweep(&mut collector, true, start, 0);
            let path = "manifests/00000000000000000004/manifest.json";
            let bytes = store
                .inner
                .cat_file(&join(&store.root, path), None, None)
                .unwrap();
            let mut manifest = Manifest::decode(&bytes).unwrap();
            let bytes = match failure {
                "generation" => {
                    manifest.generation = 5;
                    manifest.parent.as_mut().unwrap().generation = 4;
                    manifest.encode().unwrap()
                }
                "parent" => {
                    manifest.parent.as_mut().unwrap().sha256 = Checksum::of(b"wrong");
                    manifest.encode().unwrap()
                }
                "bytes" => vec![b' '; MAX_MANIFEST_BYTES + 1],
                _ => unreachable!(),
            };
            store.put(path, &bytes);
            assert!(collector
                .collect_with_clock(false, || start + Duration::from_secs(60))
                .is_err());
            assert!(store.exists(key));
            assert!(collector.observed.is_empty());
        }
    }

    #[test]
    fn malformed_generation_and_attempt_directories_are_ignored() {
        let store = Store::new();
        store.writer(WriteMode::Create).commit().unwrap();
        for path in [
            "parts/18446744073709551616/attempt/file",
            "parts/0000000000000000000x/attempt/file",
            "parts/0/attempt/file",
            "parts/00000000000000000000/bad.attempt/file",
            "parts/00000000000000000000/attempt/nested/file",
        ] {
            store.put(path, b"keep");
        }
        let mut collector = store.collector();
        let start = Instant::now();
        assert_eq!(sweep(&mut collector, false, start, 0).pending, 0);
        assert!(sweep(&mut collector, false, start, 60).eligible.is_empty());
    }

    #[test]
    fn disappeared_observation_restarts_retention() {
        let store = Store::new();
        store.writer(WriteMode::Create).commit().unwrap();
        let key = "parts/00000000000000000000/loser/file";
        store.put(key, b"orphan");
        let mut collector = store.collector();
        let start = Instant::now();
        assert_eq!(sweep(&mut collector, false, start, 0).pending, 1);
        store.inner.rm_file(&join(&store.root, key)).unwrap();
        assert_eq!(sweep(&mut collector, false, start, 60).pending, 0);
        store.put(key, b"orphan");
        assert_eq!(sweep(&mut collector, false, start, 61).pending, 1);
        assert_eq!(sweep(&mut collector, false, start, 121).deleted, [key]);
    }

    #[test]
    fn relative_memory_roots_match_absolute_listing_names() {
        let store = Store::new();
        store.writer(WriteMode::Create).commit().unwrap();
        store.put("parts/00000000000000000000/loser/file", b"orphan");
        let mut collector = OrphanCollector::new(
            Arc::new(store.inner.clone()),
            store.root.trim_start_matches('/'),
            Duration::from_secs(1),
            CleanupLimits::default(),
        )
        .unwrap();
        let start = Instant::now();
        assert_eq!(sweep(&mut collector, true, start, 0).pending, 1);
        assert_eq!(sweep(&mut collector, false, start, 1).deleted.len(), 1);
    }

    #[test]
    fn interrupted_deletion_can_be_repeated_after_retention() {
        let store = Store::new();
        store.writer(WriteMode::Create).commit().unwrap();
        for name in ["a", "b"] {
            store.put(
                &format!("parts/00000000000000000000/loser/{name}"),
                b"orphan",
            );
        }
        let mut collector = store.collector();
        let start = Instant::now();
        sweep(&mut collector, true, start, 0);
        *store.delete_fail_after.lock().unwrap() = Some(1);
        assert_eq!(
            collector
                .collect_with_clock(false, || start + Duration::from_secs(60))
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        *store.delete_fail_after.lock().unwrap() = None;
        assert_eq!(sweep(&mut collector, false, start, 61).pending, 1);
        assert_eq!(sweep(&mut collector, false, start, 121).deleted.len(), 1);
    }
}

#[cfg(test)]
mod listing_tests {
    use super::*;
    use fsspec_rs::{FileType, MemoryFs};
    use std::sync::Arc;

    #[test]
    fn child_names_reject_escapes_nested_paths_and_file_delimiters() {
        for (path, directory, expected) in [
            ("/table/parts/child", false, Some("child")),
            ("/table/parts/child/", true, Some("child")),
            ("/table/parts/child/", false, None),
            ("/other/child", false, None),
            ("/table/partsExtra/child", false, None),
            ("/table/parts/nested/child", false, None),
            ("/table/parts/.", false, None),
            ("/table/parts/..", false, None),
            ("/table/parts/", true, None),
        ] {
            let info = FileInfo {
                name: path.into(),
                size: 0,
                file_type: if directory {
                    FileType::Directory
                } else {
                    FileType::File
                },
                created: None,
                modified: None,
                extra: Default::default(),
            };
            assert_eq!(child_name(&info, "/table/parts"), expected, "{path}");
        }
    }

    #[test]
    fn invalid_limits_are_rejected_before_any_storage_access() {
        let fs: SharedFileSystem = Arc::new(MemoryFs::new());
        for limits in [
            CleanupLimits {
                max_manifest_bytes: 0,
                ..Default::default()
            },
            CleanupLimits {
                max_manifest_bytes: MAX_MANIFEST_BYTES + 1,
                ..Default::default()
            },
            CleanupLimits {
                max_generations: 0,
                ..Default::default()
            },
            CleanupLimits {
                max_entries: 0,
                ..Default::default()
            },
        ] {
            assert!(OrphanCollector::new(
                fs.clone(),
                "/unpublished",
                Duration::from_secs(1),
                limits
            )
            .is_err());
        }
        assert!(
            OrphanCollector::new(fs, "/unpublished", Duration::ZERO, CleanupLimits::default())
                .is_err()
        );
    }
}
