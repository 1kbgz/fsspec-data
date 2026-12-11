use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::RecordBatch;
use arrow::datatypes::Schema;
use arrow::pyarrow::PyArrowType;
use fsspec_data::cleanup::{CleanupLimits, OrphanCollector};
use fsspec_data::manifest::{ManifestReader, ReadLimits, Selection, Snapshot};
use fsspec_data::parts::PartLimits;
use fsspec_data::sink::{
    recover, FileDataSink, PublicationReceipt, RecoveryAction, RecoveryToken, SinkOptions,
    WriteMode,
};
use fsspec_data::watch::{ManifestWatcher, WatchOptions, WatchPosition};
use fsspec_data::{CancellationToken, DataWriter, SchemaPolicy, StreamOptions};
use fsspec_rs::{ErrorKind, FilesystemRegistry, FsOptions, OperationError, SharedFileSystem};
use pyo3::prelude::*;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::async_parquet::storage_error;
use super::{lock, to_python_error, NativeBatchStream};

fn invalid(message: &str) -> PyErr {
    storage_error(OperationError::Detailed {
        kind: ErrorKind::Invalid,
        message: message.into(),
        retry_safe: false,
    })
}
fn action(retry: bool) -> RecoveryAction {
    if retry {
        RecoveryAction::Retry
    } else {
        RecoveryAction::Observe
    }
}
fn receipt(value: PublicationReceipt) -> String {
    json!({
        "recovery": value.recovery, "sha256": value.sha256,
        "progress": value.progress, "num_rows": value.num_rows, "complete": value.complete,
        "marker_error": value.marker_error.map(|e| json!({"kind": e.kind.as_str(), "message": e.message}))
    }).to_string()
}

fn watch_options(
    start: Option<String>,
    columns: Option<Vec<String>>,
    batch_size: usize,
    poll_interval: f64,
    idle_timeout: Option<f64>,
) -> PyResult<WatchOptions> {
    Ok(WatchOptions {
        start: start
            .map(|s| serde_json::from_str::<WatchPosition>(&s))
            .transpose()
            .map_err(|e| invalid(&e.to_string()))?,
        columns,
        batch_size,
        poll_interval: Duration::try_from_secs_f64(poll_interval)
            .map_err(|_| invalid("poll_interval must be finite and positive"))?,
        idle_timeout: idle_timeout
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_| invalid("idle_timeout must be finite and nonnegative"))?,
    })
}

#[pyclass]
pub(super) struct NativeManifestTable {
    pub(super) fs: SharedFileSystem,
    pub(super) root: String,
    pub(super) limits: ReadLimits,
    pub(super) source: String,
    pub(super) async_storage: Option<(String, FsOptions)>,
}
impl NativeManifestTable {
    fn zarr_path(&self, id: &str) -> PyResult<String> {
        let hex = |s: &str, n| {
            s.len() == n
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let root = self.root.trim_end_matches('/');
        match id.split('/').collect::<Vec<_>>().as_slice() {
            [generation, publication, name]
                if generation.len() == 20
                    && generation.bytes().all(|b| b.is_ascii_digit())
                    && generation.parse::<u64>().is_ok()
                    && hex(publication, 32)
                    && (matches!(*name, "index" | "index.sha256") || hex(name, 64)) =>
            {
                Ok(format!(
                    "{root}/parts/{generation}/{publication}/zarr/{name}"
                ))
            }
            [legacy] if hex(legacy, 32) => Ok(format!("{root}/zarr/indexes/{legacy}")),
            [legacy] if hex(legacy, 64) => Ok(format!("{root}/zarr/blobs/{legacy}")),
            _ => Err(invalid("invalid Zarr object id")),
        }
    }
}

fn upload_blob(
    fs: &SharedFileSystem,
    path: &str,
    source: PathBuf,
    digest: &str,
    size: u64,
) -> Result<(), OperationError> {
    use fsspec_rs::{FsError, OpenMode, OpenOptions};

    let options = OpenOptions {
        block_size: 5 * 1024 * 1024,
        autocommit: false,
        ..Default::default()
    };
    let mut input = std::fs::File::open(source).map_err(FsError::from)?;
    let mut output = fs.open(path, OpenMode::Exclusive, Some(options))?;
    let io_result = (|| {
        let mut hash = Sha256::new();
        let mut buf = vec![0; 256 * 1024];
        let mut written = 0;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n])?;
            hash.update(&buf[..n]);
            written += n as u64;
        }
        if written != size || format!("{:x}", hash.finalize()) != digest {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "staged Zarr file changed",
            ));
        }
        output.flush()
    })();
    if let Err(e) = io_result {
        let _ = output.discard();
        return Err(FsError::from(e).into());
    }
    let Err(err) = output.commit() else {
        return Ok(());
    };
    let _ = output.discard();
    if !matches!(
        err.kind(),
        ErrorKind::Conflict
            | ErrorKind::AlreadyExists
            | ErrorKind::UnknownOutcome
            | ErrorKind::Timeout
            | ErrorKind::Unavailable
            | ErrorKind::Io
    ) {
        return Err(err.into());
    }
    // After an ambiguous completion or collision, read the immutable key in bounded ranges.
    let verify = || -> Result<bool, FsError> {
        let existing = fs.open(
            path,
            OpenMode::Read,
            Some(OpenOptions {
                block_size: 1024 * 1024,
                ..Default::default()
            }),
        )?;
        let mut hash = Sha256::new();
        let n = std::io::copy(&mut existing.take(size.saturating_add(1)), &mut hash)?;
        Ok(n == size && format!("{:x}", hash.finalize()) == digest)
    };
    match verify() {
        Ok(true) => Ok(()),
        Ok(false) => Err(OperationError::Detailed {
            kind: ErrorKind::Conflict,
            message: "immutable Zarr blob differs".into(),
            retry_safe: false,
        }),
        Err(e) => Err(OperationError::Detailed {
            kind: ErrorKind::UnknownOutcome,
            message: format!("cannot resolve Zarr blob upload: {e}"),
            retry_safe: false,
        }),
    }
}

#[pymethods]
impl NativeManifestTable {
    fn _directories(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        py.detach(|| self.fs.ls(&self.root, true))
            .map(|entries| {
                entries
                    .into_iter()
                    .filter(|info| info.file_type == fsspec_rs::FileType::Directory)
                    .filter_map(|info| {
                        std::path::Path::new(&info.name)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .map_err(|err| storage_error(err.into()))
    }

    fn _published_child(
        &self,
        py: Python<'_>,
        name: &str,
    ) -> PyResult<Option<NativeTableSnapshot>> {
        if name.len() != 10 || !name.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return Err(invalid("expected a date partition name"));
        }
        let root = format!("{}/{name}", self.root.trim_end_matches('/'));
        py.detach(|| {
            let reader = ManifestReader::new(self.fs.clone(), root, self.limits)?;
            match reader.read(Selection::Latest) {
                Ok(snapshot) if snapshot.manifest().deleted => Ok(None),
                Ok(snapshot) => Ok(Some(NativeTableSnapshot {
                    snapshot: Arc::new(snapshot),
                    resources: None,
                })),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        })
        .map_err(storage_error)
    }

    fn _put_zarr_file(&self, py: Python<'_>, id: &str, source: PathBuf, size: u64) -> PyResult<()> {
        let path = self.zarr_path(id)?;
        let digest = id.rsplit('/').next().unwrap_or_default();
        if digest.len() != 64 {
            return Err(invalid("expected Zarr blob key"));
        }
        py.detach(|| upload_blob(&self.fs, &path, source, digest, size))
            .map_err(storage_error)
    }

    fn _put_zarr_object(&self, py: Python<'_>, id: &str, data: &[u8]) -> PyResult<()> {
        let path = self.zarr_path(id)?;
        py.detach(|| fsspec_data::sink::put_exact(&self.fs, &path, data))
            .map_err(storage_error)
    }

    fn _read_zarr_object<'py>(
        &self,
        py: Python<'py>,
        id: &str,
        limit: usize,
    ) -> PyResult<Bound<'py, pyo3::types::PyBytes>> {
        let path = self.zarr_path(id)?;
        let limit = limit.min(isize::MAX as usize);
        let bytes = py
            .detach(|| fsspec_data::manifest::bounded_read(&self.fs, &path, limit))
            .map_err(storage_error)?;
        if bytes.len() > limit {
            return Err(invalid("Zarr object exceeds read limit"));
        }
        Ok(pyo3::types::PyBytes::new(py, &bytes))
    }

    fn as_source(
        &self,
        py: Python<'_>,
        path: String,
    ) -> PyResult<super::registration::NativeSource> {
        py.detach(|| {
            let reader = ManifestReader::new(self.fs.clone(), &self.root, self.limits)?;
            fsspec_data::ManifestDataSource::new(reader, self.source.clone(), path)
        })
        .map(|s| super::registration::NativeSource(Arc::new(s)))
        .map_err(super::registration::py_error)
    }

    #[new]
    fn new(
        py: Python<'_>,
        url: String,
        options: FsOptions,
        max_manifest_bytes: usize,
        max_part_bytes: usize,
        max_manifest_reads: usize,
    ) -> PyResult<Self> {
        py.detach(|| {
            // A fresh configured instance avoids process-global credential/client caching.
            let (fs, root) = FilesystemRegistry::default()
                .url_to_fs_uncached(&url, &options)
                .map_err(|e| storage_error(e.into()))?;
            let root = if fs.protocol().contains(&"file") {
                std::path::absolute(root)
                    .map_err(|e| storage_error(fsspec_rs::FsError::IoError(e).into()))?
                    .to_string_lossy()
                    .into_owned()
            } else {
                root
            };
            let limits = ReadLimits {
                max_manifest_bytes,
                max_part_bytes,
                max_manifest_reads,
            };
            ManifestReader::new(fs.clone(), &root, limits).map_err(storage_error)?;
            // Location identity excludes credentials and is stable across process restarts.
            let source = json!([
                fs.unstrip_protocol(&root),
                options.get("endpoint_url"),
                options.get("region")
            ])
            .to_string();
            let async_storage = if fs.protocol().contains(&"s3") {
                let location = fs.unstrip_protocol(&root);
                let bucket = location
                    .split_once("://")
                    .unwrap()
                    .1
                    .split('/')
                    .next()
                    .unwrap()
                    .to_owned();
                Some((bucket, options))
            } else {
                None
            };
            Ok(Self {
                async_storage,
                fs,
                root,
                limits,
                source,
            })
        })
    }

    #[pyo3(signature = (generation=None, cache_bytes=0))]
    fn snapshot(
        &self,
        py: Python<'_>,
        generation: Option<u64>,
        cache_bytes: usize,
    ) -> PyResult<NativeTableSnapshot> {
        py.detach(|| {
            let snapshot = ManifestReader::new(self.fs.clone(), &self.root, self.limits)
                .and_then(|reader| {
                    reader.read(generation.map_or(Selection::Latest, Selection::Generation))
                })
                .map_err(storage_error)?;
            if snapshot.manifest().deleted {
                return Err(storage_error(OperationError::Detailed {
                    kind: ErrorKind::NotFound,
                    message: "table is deleted".into(),
                    retry_safe: false,
                }));
            }
            Ok(NativeTableSnapshot {
                snapshot: Arc::new(snapshot.with_part_cache(cache_bytes)),
                resources: None,
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn watch(
        &self,
        py: Python<'_>,
        start: Option<String>,
        columns: Option<Vec<String>>,
        batch_size: usize,
        poll_interval: f64,
        idle_timeout: Option<f64>,
    ) -> PyResult<NativeTableWatcher> {
        let options = watch_options(start, columns, batch_size, poll_interval, idle_timeout)?;
        let cancellation = CancellationToken::new();
        let watcher = py
            .detach(|| {
                let reader = ManifestReader::new(self.fs.clone(), &self.root, self.limits)?;
                ManifestWatcher::new(reader, self.source.clone(), options, cancellation.clone())
            })
            .map_err(to_python_error)?;
        Ok(NativeTableWatcher {
            watcher: Mutex::new(watcher),
            cancellation,
        })
    }

    #[pyo3(signature = (generation=None, timeout=None, cache_bytes=0))]
    fn snapshot_async<'py>(
        &self,
        py: Python<'py>,
        generation: Option<u64>,
        timeout: Option<f64>,
        cache_bytes: usize,
    ) -> PyResult<Bound<'py, PyAny>> {
        super::async_tables::snapshot(
            self,
            py,
            generation,
            cache_bytes,
            super::async_tables::options(64 * 1024 * 1024, 1024 * 1024, timeout)?,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn watch_async<'py>(
        &self,
        py: Python<'py>,
        start: Option<String>,
        columns: Option<Vec<String>>,
        batch_size: usize,
        poll_interval: f64,
        idle_timeout: Option<f64>,
        max_batch_bytes: usize,
        read_chunk_size: usize,
        timeout: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        super::async_tables::watch(
            self,
            py,
            watch_options(start, columns, batch_size, poll_interval, idle_timeout)?,
            super::async_tables::options(max_batch_bytes, read_chunk_size, timeout)?,
        )
    }

    fn prepare_delete(&self, py: Python<'_>, expected_generation: u64) -> PyResult<String> {
        py.detach(|| {
            fsspec_data::sink::prepare_delete(
                self.fs.clone(),
                &self.root,
                expected_generation,
                self.limits,
            )
        })
        .map(|token| json!(token).to_string())
        .map_err(storage_error)
    }

    fn orphan_collector(
        &self,
        retention_seconds: f64,
        max_generations: usize,
        max_entries: usize,
    ) -> PyResult<NativeOrphanCollector> {
        let retention = Duration::try_from_secs_f64(retention_seconds)
            .map_err(|_| invalid("retention_seconds must be finite and positive"))?;
        let collector = OrphanCollector::new(
            self.fs.clone(),
            &self.root,
            retention,
            CleanupLimits {
                max_manifest_bytes: self.limits.max_manifest_bytes,
                max_generations,
                max_entries,
            },
        )
        .map_err(storage_error)?;
        Ok(NativeOrphanCollector {
            collector: Mutex::new(collector),
        })
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (schema, mode, target_part_bytes, memory_limit, max_manifest_bytes, max_history_reads, partition_values, schema_policy="exact"))]
    fn open_writer(
        &self,
        py: Python<'_>,
        schema: PyArrowType<Schema>,
        mode: &str,
        target_part_bytes: usize,
        memory_limit: usize,
        max_manifest_bytes: usize,
        max_history_reads: usize,
        partition_values: &str,
        schema_policy: &str,
    ) -> PyResult<NativeTableWriter> {
        let mode = match mode {
            "create" => WriteMode::Create,
            "append" => WriteMode::Append,
            "replace" => WriteMode::Replace,
            _ => return Err(invalid("mode must be create, append, or replace")),
        };
        let options = SinkOptions {
            parts: PartLimits {
                target_part_bytes,
                memory_limit,
            },
            max_manifest_bytes,
            max_history_reads,
            schema_policy: SchemaPolicy::parse(schema_policy)
                .map_err(|e| invalid(&e.to_string()))?,
            partition_values: serde_json::from_str(partition_values)
                .map_err(|e| invalid(&e.to_string()))?,
        };
        py.detach(|| {
            FileDataSink::open(
                self.fs.clone(),
                &self.root,
                mode,
                Arc::new(schema.0),
                options,
            )
        })
        .map(|sink| NativeTableWriter {
            sink: Mutex::new(sink),
        })
        .map_err(storage_error)
    }

    #[allow(clippy::too_many_arguments)]
    fn recover(
        &self,
        py: Python<'_>,
        token: &str,
        retry: bool,
        target_part_bytes: usize,
        memory_limit: usize,
        max_manifest_bytes: usize,
        max_history_reads: usize,
    ) -> PyResult<String> {
        let token: RecoveryToken =
            serde_json::from_str(token).map_err(|e| invalid(&e.to_string()))?;
        if token.root != self.root {
            return Err(invalid("recovery token belongs to a different table path"));
        }
        let options = SinkOptions {
            parts: PartLimits {
                target_part_bytes,
                memory_limit,
            },
            max_manifest_bytes,
            max_history_reads,
            ..SinkOptions::default()
        };
        py.detach(|| recover(self.fs.clone(), &token, &options, action(retry)))
            .map(receipt)
            .map_err(storage_error)
    }
}

#[pyclass]
struct NativeTableWatcher {
    watcher: Mutex<ManifestWatcher>,
    cancellation: CancellationToken,
}
#[pymethods]
impl NativeTableWatcher {
    #[getter]
    fn schema(&self, py: Python<'_>) -> PyArrowType<Schema> {
        PyArrowType(py.detach(|| lock(&self.watcher).schema().as_ref().clone()))
    }
    #[getter]
    fn position(&self, py: Python<'_>) -> String {
        py.detach(|| json!(lock(&self.watcher).position()).to_string())
    }
    #[getter]
    fn end_reason(&self, py: Python<'_>) -> Option<String> {
        py.detach(|| {
            lock(&self.watcher)
                .end_reason()
                .map(|reason| json!(reason).as_str().unwrap().to_owned())
        })
    }
    fn next_batch(&self, py: Python<'_>) -> PyResult<Option<(PyArrowType<RecordBatch>, String)>> {
        py.detach(|| lock(&self.watcher).next().transpose())
            .map(|value| {
                value.map(|item| (PyArrowType(item.batch), json!(item.position).to_string()))
            })
            .map_err(to_python_error)
    }
    fn cancel(&self) {
        self.cancellation.cancel();
    }
}

#[pyclass]
struct NativeOrphanCollector {
    collector: Mutex<OrphanCollector>,
}
#[pymethods]
impl NativeOrphanCollector {
    fn collect(&self, py: Python<'_>, dry_run: bool) -> PyResult<String> {
        py.detach(|| lock(&self.collector).collect(dry_run))
            .map(|report| json!(report).to_string())
            .map_err(storage_error)
    }
}

#[pyclass]
struct NativeTableWriter {
    sink: Mutex<FileDataSink>,
}
#[pymethods]
impl NativeTableWriter {
    #[getter]
    fn schema(&self, py: Python<'_>) -> PyArrowType<Schema> {
        PyArrowType(py.detach(|| lock(&self.sink).schema().as_ref().clone()))
    }
    #[getter]
    fn position(&self, py: Python<'_>) -> u64 {
        py.detach(|| lock(&self.sink).position())
    }
    #[getter]
    fn recovery_token(&self, py: Python<'_>) -> String {
        py.detach(|| json!(lock(&self.sink).recovery_token()).to_string())
    }
    fn write_batch(
        &self,
        py: Python<'_>,
        batch: PyArrowType<RecordBatch>,
        expected_position: u64,
        key: &str,
    ) -> PyResult<String> {
        py.detach(|| lock(&self.sink).write_batch(expected_position, key, &batch.0))
            .map(|value| json!(value).to_string())
            .map_err(storage_error)
    }
    fn flush(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| lock(&self.sink).flush())
            .map_err(storage_error)
    }
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| lock(&self.sink).close())
            .map_err(storage_error)
    }
    fn rewrite_from(&self, py: Python<'_>, snapshot: &NativeTableSnapshot) -> PyResult<String> {
        py.detach(|| lock(&self.sink).rewrite_from(&snapshot.snapshot))
            .map(receipt)
            .map_err(storage_error)
    }

    fn publish(&self, py: Python<'_>, complete: bool) -> PyResult<String> {
        py.detach(|| {
            let mut sink = lock(&self.sink);
            if complete {
                sink.finish()
            } else {
                sink.commit()
            }
        })
        .map(receipt)
        .map_err(storage_error)
    }
    fn resolve(&self, py: Python<'_>, retry: bool) -> PyResult<String> {
        py.detach(|| lock(&self.sink).resolve(action(retry)))
            .map(receipt)
            .map_err(storage_error)
    }
}

#[pyclass]
pub(super) struct NativeTableSnapshot {
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) resources: Option<Arc<super::async_tables::Resources>>,
}
#[pymethods]
impl NativeTableSnapshot {
    #[getter]
    fn independent_source(&self) -> bool {
        self.resources.is_some()
    }

    fn scan_identity(
        &self,
        source: &super::scan_identity::PythonSourceIdentity,
        request: &str,
        batch_size: usize,
        row_limit: Option<usize>,
        byte_limit: Option<usize>,
    ) -> PyResult<super::scan_identity::PythonScanIdentity> {
        let request = super::filters::scan_request(Some(request), None, 0)?;
        self.snapshot
            .scan_identity(
                source.0.clone(),
                &request,
                StreamOptions {
                    batch_size,
                    row_limit,
                    byte_limit,
                },
            )
            .map(super::scan_identity::PythonScanIdentity)
            .map_err(to_python_error)
    }

    #[getter]
    fn schema(&self) -> PyArrowType<Schema> {
        PyArrowType(self.snapshot.manifest().schema.clone())
    }
    #[getter]
    fn state(&self) -> String {
        json!(self.snapshot.state()).to_string()
    }
    #[getter]
    fn metadata(&self) -> String {
        json!(self.snapshot.manifest()).to_string()
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_async<'py>(
        &self,
        py: Python<'py>,
        columns: Option<Vec<String>>,
        batch_size: usize,
        row_limit: Option<usize>,
        byte_limit: Option<usize>,
        row_offset: usize,
        max_batch_bytes: usize,
        read_chunk_size: usize,
        timeout: Option<f64>,
        request: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        super::async_tables::scan_with_resources(
            py,
            self.snapshot.clone(),
            super::filters::scan_request(request, columns, row_offset)?,
            StreamOptions {
                batch_size,
                row_limit,
                byte_limit,
            },
            super::async_tables::options(max_batch_bytes, read_chunk_size, timeout)?,
            self.resources.clone(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn scan(
        &self,
        py: Python<'_>,
        columns: Option<Vec<String>>,
        batch_size: usize,
        row_limit: Option<usize>,
        byte_limit: Option<usize>,
        row_offset: usize,
        request: Option<&str>,
    ) -> PyResult<(PyArrowType<Schema>, Py<NativeBatchStream>)> {
        let stream = self
            .snapshot
            .scan_request(
                super::filters::scan_request(request, columns, row_offset)?,
                StreamOptions {
                    batch_size,
                    row_limit,
                    byte_limit,
                },
                CancellationToken::new(),
            )
            .map_err(to_python_error)?;
        Ok((
            PyArrowType(stream.schema.as_ref().clone()),
            Py::new(py, NativeBatchStream::new(stream))?,
        ))
    }
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeManifestTable>()?;
    module.add_class::<NativeOrphanCollector>()?;
    module.add_class::<NativeTableWatcher>()?;
    module.add_class::<NativeTableWriter>()?;
    module.add_class::<NativeTableSnapshot>()?;
    Ok(())
}
