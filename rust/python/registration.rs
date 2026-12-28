use super::{lock, NativeBatchStream, PythonReader};
use arrow::{
    array::RecordBatch,
    datatypes::{Schema, SchemaRef},
    pyarrow::PyArrowType,
};
use fsspec_data::{
    sink::{DataSink, DataWriter, RecoveryAction, WriteMode},
    *,
};
use fsspec_rs::{ErrorKind, FsOptions, OperationError};
use pyo3::{
    prelude::*,
    types::{PyBytes, PyCapsule, PyDict},
};
use serde_json::{json, Value};
use std::{
    io::{Read, Seek, SeekFrom},
    sync::{Arc, Mutex},
};

pub(super) fn error(error: PyErr) -> InterchangeError {
    crate::attach_callback(|py| {
        let value = error.value(py);
        let name = value
            .getattr("kind")
            .and_then(|v| v.extract::<String>())
            .unwrap_or_default();
        let kind = match name.as_str() {
            "conflict" => ErrorKind::Conflict,
            "gap" => ErrorKind::Gap,
            "unavailable" => ErrorKind::Unavailable,
            "timeout" => ErrorKind::Timeout,
            "corrupt" => ErrorKind::Corrupt,
            "cancelled" => ErrorKind::Cancelled,
            "unknown_outcome" => ErrorKind::UnknownOutcome,
            "not_found" => ErrorKind::NotFound,
            "already_exists" => ErrorKind::AlreadyExists,
            "permission_denied" => ErrorKind::PermissionDenied,
            "invalid" => ErrorKind::Invalid,
            "not_supported" => ErrorKind::NotSupported,
            _ if error.is_instance_of::<pyo3::exceptions::PyFileNotFoundError>(py) => {
                ErrorKind::NotFound
            }
            _ if error.is_instance_of::<pyo3::exceptions::PyFileExistsError>(py) => {
                ErrorKind::AlreadyExists
            }
            _ if error.is_instance_of::<pyo3::exceptions::PyPermissionError>(py) => {
                ErrorKind::PermissionDenied
            }
            _ if error.is_instance_of::<pyo3::exceptions::PyTimeoutError>(py) => ErrorKind::Timeout,
            _ if error.is_instance_of::<pyo3::exceptions::PyNotImplementedError>(py) => {
                ErrorKind::NotSupported
            }
            _ => ErrorKind::Other,
        };
        let retry_safe = value
            .getattr("retry_safe")
            .and_then(|v| v.extract::<bool>())
            .unwrap_or(false);
        OperationError::Detailed {
            kind,
            message: error.to_string(),
            retry_safe: retry_safe && kind != ErrorKind::UnknownOutcome,
        }
        .into()
    })
}
fn write_error(e: InterchangeError) -> OperationError {
    match e {
        InterchangeError::Operation(e) => e,
        InterchangeError::FileSystem(e) => e.into(),
        e => OperationError::Detailed {
            kind: ErrorKind::Other,
            message: e.to_string(),
            retry_safe: false,
        },
    }
}
pub(super) fn py_error(e: InterchangeError) -> PyErr {
    match e {
        InterchangeError::Operation(e) => super::async_parquet::storage_error(e),
        InterchangeError::FileSystem(e) => super::async_parquet::storage_error(e.into()),
        e => super::to_python_error(e),
    }
}
fn document(value: &Bound<'_, PyAny>) -> PyResult<Value> {
    let text: String = value
        .py()
        .import("fsspec_data.registration")?
        .getattr("_document")?
        .call1((value,))?
        .extract()?;
    serde_json::from_str(&text).map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
}
fn py_json<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    py.import("json")?
        .call_method1("loads", (value.to_string(),))
}
fn node(value: &Bound<'_, PyAny>) -> PyResult<Node> {
    fn facets(value: Bound<'_, PyAny>) -> PyResult<std::collections::BTreeSet<Facet>> {
        value
            .try_iter()?
            .map(|v| match v?.extract::<String>()?.as_str() {
                "children" => Ok(Facet::Children),
                "table" => Ok(Facet::Table),
                "array" => Ok(Facet::Array),
                "watch" => Ok(Facet::Watch),
                "raw" => Ok(Facet::Raw),
                "metadata" => Ok(Facet::Metadata),
                _ => Err(pyo3::exceptions::PyValueError::new_err("unknown facet")),
            })
            .collect()
    }
    let format = value.getattr("native_format")?;
    let node = Node {
        path: value.getattr("path")?.extract()?,
        facets: facets(value.getattr("facets")?)?,
        writable: facets(value.getattr("writable")?)?,
        native_format: if format.is_none() {
            None
        } else {
            Some(DataFormat::new(&format.extract::<String>()?).map_err(py_error)?)
        },
    };
    if !node.writable.is_subset(&node.facets) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "writable facets must be present",
        ));
    }
    Ok(node)
}
fn node_json(node: Node) -> Value {
    json!({"path":node.path,"facets":node.facets.iter().map(|f|f.as_str()).collect::<Vec<_>>(),"writable":node.writable.iter().map(|f|f.as_str()).collect::<Vec<_>>(),"native_format":node.native_format.as_ref().map(|f|f.as_str())})
}
struct PythonSource(Py<PyAny>, Option<pyo3_async_runtimes::TaskLocals>);
impl DataSource for PythonSource {
    fn watch(
        &self,
        path: &str,
        request: WatchRequest,
        cancellation: CancellationToken,
    ) -> Result<WatchStream> {
        super::source_watch::python_watch(&self.0, path, request, cancellation)
    }

    fn array_info(&self, path: &str) -> Result<ArrayInfo> {
        let value = crate::attach_callback(|py| {
            document(
                &self
                    .0
                    .bind(py)
                    .call_method1("array_info", (path,))?
                    .call_method0("to_dict")?,
            )
        })
        .map_err(error)?;
        let info: ArrayInfo = serde_json::from_value(value)?;
        info.validate()?;
        Ok(info)
    }
    fn read_array_async(
        self: Arc<Self>,
        path: String,
        selection: ArraySelection,
        options: ArrayReadOptions,
        control: ArrayReadControl,
    ) -> futures::future::BoxFuture<'static, Result<ArrayBlock>> {
        Box::pin(async move {
            control.check()?;
            let reader = crate::attach_callback(|py| -> PyResult<_> {
                let base = py.import("fsspec_data.describe")?.getattr("DataSource")?.getattr("read_array_async")?;
                if self.0.bind(py).get_type().getattr("read_array_async")?.is(&base) { return Ok(None); }
                let locals = match self.0.bind(py).getattr("asyncio_loop") {
                    Ok(loop_) => pyo3_async_runtimes::TaskLocals::new(loop_).copy_context(py)?,
                    Err(_) => self.1.clone().ok_or_else(|| pyo3::exceptions::PyRuntimeError::new_err("async array provider requires asyncio_loop or registration on its running loop"))?,
                };
                let remaining = control.deadline.map(|t| t.saturating_duration_since(std::time::Instant::now()).as_secs_f64());
                let provider = py.import("fsspec_data.arrays")?.getattr("_ArrayRead")?.call1((
                    self.0.bind(py), &path, py_json(py, &json!(selection))?, options.max_elements, options.max_bytes, remaining,
                ))?;
                Ok(Some(super::async_source::PythonReader::new(provider.unbind(), locals)))
            }).map_err(error)?;
            let Some(mut reader) = reader else {
                return fsspec_data::async_arrays::read_sync(
                    self, path, selection, options, control,
                )
                .await;
            };
            let result = control
                .wait(async {
                    let tensor = reader.call("_read").map_err(error)?.await.map_err(error)?;
                    let batch =
                        crate::attach_callback(|py| tensor.extract::<PyArrowType<RecordBatch>>(py))
                            .map_err(error)?;
                    let block = ArrayBlock::from_tensor(&batch.0)?;
                    options.check(block.info())?;
                    Ok(block)
                })
                .await;
            reader.close().await?;
            result
        })
    }
    fn read_array(
        &self,
        path: &str,
        selection: &ArraySelection,
        options: ArrayReadOptions,
    ) -> Result<ArrayBlock> {
        let batch = crate::attach_callback(|py| -> PyResult<PyArrowType<RecordBatch>> {
            let kwargs = PyDict::new(py);
            kwargs.set_item(
                "selection",
                py_json(py, &serde_json::to_value(selection).unwrap())?,
            )?;
            kwargs.set_item("max_elements", options.max_elements)?;
            kwargs.set_item("max_bytes", options.max_bytes)?;
            self.0
                .bind(py)
                .call_method("read_array", (path,), Some(&kwargs))?
                .call_method0("to_tensor")?
                .extract()
        })
        .map_err(error)?;
        let block = ArrayBlock::from_tensor(&batch.0)?;
        options.check(block.info())?;
        Ok(block)
    }

    fn watch_async(
        self: Arc<Self>,
        path: String,
        request: fsspec_data::WatchRequest,
        deadline: Option<std::time::Instant>,
        cancellation: CancellationToken,
    ) -> futures::future::BoxFuture<'static, Result<fsspec_data::AsyncWatchStream>> {
        let native = crate::attach_callback(|py| -> PyResult<bool> {
            let base = py
                .import("fsspec_data.describe")?
                .getattr("DataSource")?
                .getattr("watch_async")?;
            Ok(!self.0.bind(py).get_type().getattr("watch_async")?.is(&base))
        });
        match native {
            Ok(false) => fsspec_data::async_watch::watch_sync_async(
                self,
                path,
                request,
                deadline,
                cancellation,
            ),
            Err(e) => Box::pin(async move { Err(error(e)) }),
            Ok(true) => Box::pin(async move {
                super::async_watch::python_watch(
                    &self.0,
                    self.1.clone(),
                    path,
                    request,
                    deadline,
                    cancellation,
                )
                .await
            }),
        }
    }

    fn scan_async(
        self: Arc<Self>,
        path: String,
        request: ScanRequest,
        options: SourceScanOptions,
        cancellation: CancellationToken,
    ) -> futures::future::BoxFuture<'static, Result<AsyncSourceStream>> {
        let native = crate::attach_callback(|py| -> PyResult<bool> {
            let base = py
                .import("fsspec_data.describe")?
                .getattr("DataSource")?
                .getattr("scan_async")?;
            Ok(!self.0.bind(py).get_type().getattr("scan_async")?.is(&base))
        });
        match native {
            Ok(false) => fsspec_data::async_source::scan_sync_async(
                self,
                path,
                request,
                options,
                cancellation,
            ),
            Err(e) => Box::pin(async move { Err(error(e)) }),
            Ok(true) => Box::pin(async move {
                super::async_source::python_scan(
                    &self.0,
                    self.1.clone(),
                    path,
                    request,
                    options,
                    cancellation,
                )
                .await
            }),
        }
    }

    fn describe(&self, path: &str) -> Result<Node> {
        crate::attach_callback(|py| node(&self.0.bind(py).call_method1("describe", (path,))?))
            .map_err(error)
    }
    fn children(&self, path: &str) -> Result<Vec<Node>> {
        crate::attach_callback(|py| {
            self.0
                .bind(py)
                .call_method1("children", (path,))?
                .try_iter()?
                .map(|n| node(&n?))
                .collect::<PyResult<_>>()
        })
        .map_err(error)
    }
    fn metadata(&self, path: &str) -> Result<Metadata> {
        let value = crate::attach_callback(|py| {
            document(&self.0.bind(py).call_method1("metadata", (path,))?)
        })
        .map_err(error)?;
        Ok(serde_json::from_value(value)?)
    }
    fn schema(&self, path: &str) -> Result<SchemaRef> {
        crate::attach_callback(|py| {
            self.0
                .bind(py)
                .call_method1("schema", (path,))?
                .extract::<PyArrowType<Schema>>()
                .map(|s| Arc::new(s.0))
        })
        .map_err(error)
    }
    fn scan(
        &self,
        path: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.scan_selected(path, &ScanSelection::default(), options, cancellation)
    }
    fn scan_columns(
        &self,
        path: &str,
        columns: &[String],
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.scan_selected(
            path,
            &ScanSelection {
                columns: Some(columns.to_vec()),
                row_offset: 0,
            },
            options,
            cancellation,
        )
    }
    fn scan_selected(
        &self,
        path: &str,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let (schema, iterator) = crate::attach_callback(|py| {
            let kwargs = PyDict::new(py);
            kwargs.set_item("columns", &selection.columns)?;
            kwargs.set_item("row_offset", selection.row_offset)?;
            kwargs.set_item("batch_size", options.batch_size)?;
            kwargs.set_item("row_limit", options.row_limit)?;
            kwargs.set_item("byte_limit", options.byte_limit)?;
            let stream = self
                .0
                .bind(py)
                .call_method("scan_selected", (path,), Some(&kwargs))?;
            let schema = stream
                .getattr("schema")?
                .extract::<PyArrowType<Schema>>()?
                .0;
            Ok::<_, PyErr>((Arc::new(schema), stream.try_iter()?.into_any().unbind()))
        })
        .map_err(error)?;
        DecodedStream::new(
            schema,
            Box::new(PythonBatches(iterator)),
            options,
            cancellation,
        )
    }
    fn scan_request(
        &self,
        path: &str,
        request: &ScanRequest,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        if cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        let (schema, iterator) = crate::attach_callback(|py| {
            let fields = PyDict::new(py);
            fields.set_item("columns", &request.columns)?;
            fields.set_item("row_offset", request.row_offset)?;
            fields.set_item("filter", py_json(py, &json!(request.filter))?)?;
            let request = py
                .import("fsspec_data")?
                .getattr("ScanRequest")?
                .call((), Some(&fields))?;
            let kwargs = PyDict::new(py);
            kwargs.set_item("batch_size", options.batch_size)?;
            kwargs.set_item("row_limit", options.row_limit)?;
            kwargs.set_item("byte_limit", options.byte_limit)?;
            let stream =
                self.0
                    .bind(py)
                    .call_method("scan_request", (path, request), Some(&kwargs))?;
            let schema = stream
                .getattr("schema")?
                .extract::<PyArrowType<Schema>>()?
                .0;
            Ok::<_, PyErr>((Arc::new(schema), stream.try_iter()?.into_any().unbind()))
        })
        .map_err(error)?;
        DecodedStream::new(
            schema,
            Box::new(PythonBatches(iterator)),
            options,
            cancellation,
        )
    }
    fn open_raw(&self, path: &str) -> Result<Box<dyn CodecReader>> {
        crate::attach_callback(|py| {
            self.0
                .bind(py)
                .call_method1("open_raw", (path,))
                .map(|r| Box::new(PythonReader { source: r.unbind() }) as Box<dyn CodecReader>)
        })
        .map_err(error)
    }
}
pub(super) struct PythonBatches(pub Py<PyAny>);
impl Iterator for PythonBatches {
    type Item = Result<RecordBatch>;
    fn next(&mut self) -> Option<Self::Item> {
        crate::attach_callback(|py| match self.0.bind(py).call_method0("__next__") {
            Ok(batch) => Some(
                batch
                    .extract::<PyArrowType<RecordBatch>>()
                    .map(|b| b.0)
                    .map_err(error),
            ),
            Err(e) if e.is_instance_of::<pyo3::exceptions::PyStopIteration>(py) => None,
            Err(e) => Some(Err(error(e))),
        })
    }
}
impl Drop for PythonBatches {
    fn drop(&mut self) {
        crate::attach_callback(|py| {
            if let Ok(cancel) = self
                .0
                .bind(py)
                .getattr("cancel")
                .or_else(|_| self.0.bind(py).getattr("close"))
            {
                let _ = cancel.call0();
            }
        });
    }
}
struct PythonSink(Py<PyAny>);
impl DataSink for PythonSink {
    type Options = Value;
    type Writer = RegisteredWriter;
    fn open_writer(
        &self,
        schema: SchemaRef,
        mode: WriteMode,
        options: Value,
    ) -> std::result::Result<RegisteredWriter, OperationError> {
        crate::attach_callback(|py| {
            let kwargs = PyDict::new(py);
            kwargs.set_item(
                "mode",
                match mode {
                    WriteMode::Create => "create",
                    WriteMode::Append => "append",
                    WriteMode::Replace => "replace",
                },
            )?;
            kwargs.set_item("options", py_json(py, &options)?)?;
            let writer = self.0.bind(py).call_method(
                "open_writer",
                (PyArrowType(schema.as_ref().clone()),),
                Some(&kwargs),
            )?;
            let position = writer.getattr("position")?.extract()?;
            let progress_unit = writer.getattr("progress_unit")?.extract()?;
            let schema = Arc::new(
                writer
                    .getattr("schema")?
                    .extract::<PyArrowType<Schema>>()?
                    .0,
            );
            Ok(RegisteredWriter::from_erased(Box::new(PythonWriter {
                writer: writer.unbind(),
                position,
                progress_unit,
                schema,
                closed: false,
            })))
        })
        .map_err(|e| write_error(error(e)))
    }
}
struct PythonWriter {
    writer: Py<PyAny>,
    position: u64,
    progress_unit: String,
    schema: SchemaRef,
    closed: bool,
}
impl PythonWriter {
    fn command(
        &mut self,
        name: &str,
        retry: Option<bool>,
    ) -> std::result::Result<Value, OperationError> {
        crate::attach_callback(|py| {
            let kwargs = PyDict::new(py);
            if let Some(retry) = retry {
                kwargs.set_item("retry", retry)?;
            }
            let result = self.writer.bind(py).call_method(name, (), Some(&kwargs));
            if let Ok(position) = self
                .writer
                .bind(py)
                .getattr("position")
                .and_then(|v| v.extract())
            {
                self.position = position;
            }
            let result = result?;
            if matches!(name, "close" | "abort") {
                self.closed = true;
            }
            document(&result)
        })
        .map_err(|e| write_error(error(e)))
    }
}
impl DataWriter for PythonWriter {
    type BatchReceipt = Value;
    type PublicationReceipt = Value;
    type RecoveryToken = std::result::Result<Value, OperationError>;
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
    fn position(&self) -> u64 {
        self.position
    }
    fn progress_unit(&self) -> &str {
        &self.progress_unit
    }
    fn recovery_token(&self) -> Self::RecoveryToken {
        crate::attach_callback(|py| document(&self.writer.bind(py).getattr("recovery_token")?))
            .map_err(|e| write_error(error(e)))
    }
    fn write_batch(
        &mut self,
        position: u64,
        key: &str,
        batch: &RecordBatch,
    ) -> std::result::Result<Value, OperationError> {
        crate::attach_callback(|py| {
            let kwargs = PyDict::new(py);
            kwargs.set_item("expected_position", position)?;
            kwargs.set_item("key", key)?;
            let result = self.writer.bind(py).call_method(
                "write_batch",
                (PyArrowType(batch.clone()),),
                Some(&kwargs),
            );
            if let Ok(position) = self
                .writer
                .bind(py)
                .getattr("position")
                .and_then(|v| v.extract())
            {
                self.position = position;
            }
            document(&result?)
        })
        .map_err(|e| write_error(error(e)))
    }
    fn flush(&mut self) -> std::result::Result<(), OperationError> {
        self.command("flush", None).map(|_| ())
    }
    fn commit(&mut self) -> std::result::Result<Value, OperationError> {
        self.command("commit", None)
    }
    fn finish(&mut self) -> std::result::Result<Value, OperationError> {
        self.command("finish", None)
    }
    fn abort(&mut self) -> std::result::Result<(), OperationError> {
        self.command("abort", None).map(|_| ())
    }
    fn close(&mut self) -> std::result::Result<(), OperationError> {
        self.command("close", None).map(|_| ())
    }
    fn resolve(&mut self, action: RecoveryAction) -> std::result::Result<Value, OperationError> {
        self.command("resolve", Some(matches!(action, RecoveryAction::Retry)))
    }
}
impl Drop for PythonWriter {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.command("close", None);
        }
    }
}

struct PythonSourceFactory(Py<PyAny>, Option<pyo3_async_runtimes::TaskLocals>);
impl DataSourceFactory for PythonSourceFactory {
    fn open(&self, url: &str, options: &FsOptions) -> Result<OpenedSource> {
        crate::attach_callback(|py| {
            let (source, path): (Py<PyAny>, String) =
                self.0.bind(py).call1((url, options.clone()))?.extract()?;
            Ok((
                Arc::new(PythonSource(source, self.1.clone())) as Arc<dyn DataSource>,
                path,
            ))
        })
        .map_err(error)
    }
}
struct PythonSinkFactory(Py<PyAny>);
impl DataSinkFactory for PythonSinkFactory {
    fn open(&self, url: &str, options: &FsOptions) -> Result<RegisteredSink> {
        crate::attach_callback(|py| {
            self.0
                .bind(py)
                .call1((url, options.clone()))
                .map(|s| RegisteredSink::from_erased(Arc::new(PythonSink(s.unbind()))))
        })
        .map_err(error)
    }
}
#[pyfunction]
fn register_data_factory(
    py: Python<'_>,
    kind: &str,
    protocol: &str,
    factory: Py<PyAny>,
    replace: bool,
) -> PyResult<()> {
    match kind {
        "source" => register_source(
            protocol,
            PythonSourceFactory(
                factory,
                pyo3_async_runtimes::TaskLocals::with_running_loop(py)
                    .and_then(|v| v.copy_context(py))
                    .ok(),
            ),
            replace,
        ),
        "sink" => register_sink(protocol, PythonSinkFactory(factory), replace),
        _ => {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "invalid registry kind",
            ))
        }
    }
    .map_err(py_error)
}
#[pyfunction]
fn python_data_factory(py: Python<'_>, kind: &str, protocol: &str) -> PyResult<Option<Py<PyAny>>> {
    match kind {
        "source" => Ok(registry_abi::local_source_factory(protocol)
            .map_err(py_error)?
            .and_then(|f| {
                (f.as_ref() as &dyn std::any::Any)
                    .downcast_ref::<PythonSourceFactory>()
                    .map(|f| f.0.clone_ref(py))
            })),
        "sink" => Ok(registry_abi::local_sink_factory(protocol)
            .map_err(py_error)?
            .and_then(|f| {
                (f.as_ref() as &dyn std::any::Any)
                    .downcast_ref::<PythonSinkFactory>()
                    .map(|f| f.0.clone_ref(py))
            })),
        _ => Err(pyo3::exceptions::PyValueError::new_err(
            "invalid registry kind",
        )),
    }
}
#[pyfunction]
fn data_protocols(kind: &str) -> PyResult<Vec<String>> {
    registry_abi::protocols(kind).map_err(py_error)
}
#[pyfunction]
fn data_storage_options_schema(
    py: Python<'_>,
    kind: &str,
    protocol: &str,
) -> PyResult<Option<String>> {
    py.detach(|| registry_abi::storage_options_schema(kind, protocol))
        .map_err(py_error)
}
#[pyfunction]
fn open_registered_source(
    py: Python<'_>,
    url: String,
    options: FsOptions,
) -> PyResult<(NativeSource, String)> {
    py.detach(|| open_source(&url, &options))
        .map(|(source, path)| (NativeSource(source), path))
        .map_err(py_error)
}
#[pyfunction]
fn open_registered_sink(py: Python<'_>, url: String, options: FsOptions) -> PyResult<NativeSink> {
    py.detach(|| open_sink(&url, &options))
        .map(NativeSink)
        .map_err(py_error)
}
#[pyclass]
pub(super) struct NativeSource(pub(super) Arc<dyn DataSource>);
#[pymethods]
impl NativeSource {
    #[pyo3(signature = (path, request, timeout=None))]
    fn watch_async<'py>(
        &self,
        py: Python<'py>,
        path: String,
        request: &str,
        timeout: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        super::async_watch::open(py, self.0.clone(), path, request, timeout)
    }

    fn watch(
        &self,
        py: Python<'_>,
        path: &str,
        request: &str,
    ) -> PyResult<super::source_watch::NativeSourceWatch> {
        let request: WatchRequest = serde_json::from_str(request)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        py.detach(|| self.0.watch(path, request, CancellationToken::new()))
            .map(super::source_watch::NativeSourceWatch::new)
            .map_err(py_error)
    }

    fn array_info(&self, py: Python<'_>, path: String) -> PyResult<String> {
        py.detach(|| {
            self.0.array_info(&path).and_then(|info| {
                info.validate()?;
                Ok(serde_json::to_string(&info)?)
            })
        })
        .map_err(py_error)
    }
    #[pyo3(signature=(path, selection, max_elements, max_bytes, timeout=None))]
    fn read_array_async<'py>(
        &self,
        py: Python<'py>,
        path: String,
        selection: &str,
        max_elements: usize,
        max_bytes: usize,
        timeout: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let selection = serde_json::from_str(selection)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        let deadline = super::async_tables::options(max_bytes, 1, timeout)?.deadline;
        let control = ArrayReadControl {
            deadline,
            cancellation: Default::default(),
        };
        struct Cancel(CancellationToken);
        impl Drop for Cancel {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let guard = Cancel(control.cancellation.clone());
        let source = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let _guard = guard;
            let options = ArrayReadOptions {
                max_elements,
                max_bytes,
            };
            let block = control
                .wait(source.read_array_async(path, selection, options, control.clone()))
                .await
                .map_err(super::async_parquet::scan_error)?;
            options.check(block.info()).map_err(py_error)?;
            Ok(super::arrays::NativeArrayBlock(block))
        })
    }
    fn read_array(
        &self,
        py: Python<'_>,
        path: String,
        selection: &str,
        max_elements: usize,
        max_bytes: usize,
    ) -> PyResult<super::arrays::NativeArrayBlock> {
        let selection = serde_json::from_str(selection)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        py.detach(|| {
            self.0.read_array(
                &path,
                &selection,
                ArrayReadOptions {
                    max_elements,
                    max_bytes,
                },
            )
        })
        .map(super::arrays::NativeArrayBlock)
        .map_err(py_error)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_async<'py>(
        &self,
        py: Python<'py>,
        path: String,
        request: &str,
        batch_size: usize,
        row_limit: Option<usize>,
        byte_limit: Option<usize>,
        max_batch_bytes: usize,
        timeout: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        super::async_source::open(
            py,
            self.0.clone(),
            path,
            request,
            batch_size,
            row_limit,
            byte_limit,
            max_batch_bytes,
            timeout,
        )
    }
    fn describe(&self, py: Python<'_>, path: String) -> PyResult<String> {
        py.detach(|| self.0.describe(&path))
            .map(|n| node_json(n).to_string())
            .map_err(py_error)
    }
    fn children(&self, py: Python<'_>, path: String) -> PyResult<String> {
        py.detach(|| self.0.children(&path))
            .map(|n| json!(n.into_iter().map(node_json).collect::<Vec<_>>()).to_string())
            .map_err(py_error)
    }
    fn metadata(&self, py: Python<'_>, path: String) -> PyResult<String> {
        py.detach(|| self.0.metadata(&path))
            .map(|m| json!(m).to_string())
            .map_err(py_error)
    }
    fn schema(&self, py: Python<'_>, path: String) -> PyResult<PyArrowType<Schema>> {
        py.detach(|| self.0.schema(&path))
            .map(|s| PyArrowType(s.as_ref().clone()))
            .map_err(py_error)
    }
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(path, columns, row_offset, batch_size, row_limit, byte_limit))]
    fn scan(
        &self,
        py: Python<'_>,
        path: String,
        columns: Option<Vec<String>>,
        row_offset: usize,
        batch_size: usize,
        row_limit: Option<usize>,
        byte_limit: Option<usize>,
    ) -> PyResult<(PyArrowType<Schema>, NativeBatchStream)> {
        py.detach(|| {
            self.0.scan_selected(
                &path,
                &ScanSelection {
                    columns,
                    row_offset,
                },
                StreamOptions {
                    batch_size,
                    row_limit,
                    byte_limit,
                },
                CancellationToken::new(),
            )
        })
        .map(|s| {
            (
                PyArrowType(s.schema.as_ref().clone()),
                NativeBatchStream::new(s),
            )
        })
        .map_err(py_error)
    }
    fn scan_request(
        &self,
        py: Python<'_>,
        path: String,
        request: &str,
        batch_size: usize,
        row_limit: Option<usize>,
        byte_limit: Option<usize>,
    ) -> PyResult<(PyArrowType<Schema>, NativeBatchStream)> {
        let request = super::filters::scan_request(Some(request), None, 0)?;
        py.detach(|| {
            self.0.scan_request(
                &path,
                &request,
                StreamOptions {
                    batch_size,
                    row_limit,
                    byte_limit,
                },
                CancellationToken::new(),
            )
        })
        .map(|stream| {
            (
                PyArrowType(stream.schema.as_ref().clone()),
                NativeBatchStream::new(stream),
            )
        })
        .map_err(py_error)
    }
    fn open_raw(&self, py: Python<'_>, path: String) -> PyResult<NativeRaw> {
        py.detach(|| self.0.open_raw(&path))
            .map(|f| NativeRaw(Mutex::new(Some(f))))
            .map_err(py_error)
    }
}
#[pyclass]
struct NativeSink(RegisteredSink);
#[pymethods]
impl NativeSink {
    fn open_writer(
        &self,
        py: Python<'_>,
        schema: PyArrowType<Schema>,
        mode: &str,
        options: &str,
    ) -> PyResult<NativeWriter> {
        let mode = match mode {
            "create" => WriteMode::Create,
            "append" => WriteMode::Append,
            "replace" => WriteMode::Replace,
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "invalid write mode",
                ))
            }
        };
        let options = serde_json::from_str(options).map_err(|e| py_error(e.into()))?;
        py.detach(|| self.0.open_writer(Arc::new(schema.0), mode, options))
            .map(|w| NativeWriter(Mutex::new(w)))
            .map_err(super::async_parquet::storage_error)
    }
}
#[pyclass]
struct NativeWriter(Mutex<RegisteredWriter>);
#[pymethods]
impl NativeWriter {
    #[getter]
    fn schema(&self, py: Python<'_>) -> PyArrowType<Schema> {
        py.detach(|| PyArrowType(lock(&self.0).schema().as_ref().clone()))
    }
    #[getter]
    fn position(&self, py: Python<'_>) -> u64 {
        py.detach(|| lock(&self.0).position())
    }
    #[getter]
    fn progress_unit(&self, py: Python<'_>) -> String {
        py.detach(|| lock(&self.0).progress_unit().to_owned())
    }
    fn recovery_token(&self, py: Python<'_>) -> PyResult<String> {
        py.detach(|| lock(&self.0).recovery_token())
            .map(|v| v.to_string())
            .map_err(super::async_parquet::storage_error)
    }
    fn write_batch(
        &self,
        py: Python<'_>,
        batch: PyArrowType<RecordBatch>,
        position: u64,
        key: String,
    ) -> PyResult<String> {
        py.detach(|| lock(&self.0).write_batch(position, &key, &batch.0))
            .map(|v| v.to_string())
            .map_err(super::async_parquet::storage_error)
    }
    fn command(&self, py: Python<'_>, name: String) -> PyResult<String> {
        py.detach(|| {
            let mut writer = lock(&self.0);
            match name.as_str() {
                "flush" => writer.flush().map(|_| Value::Null),
                "commit" => writer.commit(),
                "finish" => writer.finish(),
                "abort" => writer.abort().map(|_| Value::Null),
                "close" => writer.close().map(|_| Value::Null),
                "resolve" => writer.resolve(RecoveryAction::Observe),
                "retry" => writer.resolve(RecoveryAction::Retry),
                _ => Err(OperationError::Detailed {
                    kind: ErrorKind::Invalid,
                    message: "invalid writer command".into(),
                    retry_safe: false,
                }),
            }
        })
        .map(|v| v.to_string())
        .map_err(super::async_parquet::storage_error)
    }
}
#[pyclass]
struct NativeRaw(Mutex<Option<Box<dyn CodecReader>>>);
#[pymethods]
impl NativeRaw {
    #[pyo3(signature=(size=-1))]
    fn read<'py>(&self, py: Python<'py>, size: isize) -> PyResult<Bound<'py, PyBytes>> {
        let data = py.detach(|| {
            let mut guard = lock(&self.0);
            let file = guard
                .as_mut()
                .ok_or_else(|| std::io::Error::other("file is closed"))?;
            let mut data = Vec::new();
            if size < 0 {
                file.read_to_end(&mut data)?;
            } else {
                file.take(size as u64).read_to_end(&mut data)?;
            }
            Ok::<_, std::io::Error>(data)
        })?;
        Ok(PyBytes::new(py, &data))
    }
    #[pyo3(signature=(offset,whence=0))]
    fn seek(&self, py: Python<'_>, offset: i64, whence: u8) -> PyResult<u64> {
        let position = match whence {
            0 if offset >= 0 => SeekFrom::Start(offset as u64),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return Err(pyo3::exceptions::PyValueError::new_err("invalid seek")),
        };
        Ok(py.detach(|| {
            lock(&self.0)
                .as_mut()
                .ok_or_else(|| std::io::Error::other("file is closed"))?
                .seek(position)
        })?)
    }
    fn tell(&self, py: Python<'_>) -> PyResult<u64> {
        self.seek(py, 0, 1)
    }
    fn close(&self, py: Python<'_>) {
        py.detach(|| {
            let file = lock(&self.0).take();
            drop(file);
        });
    }
    #[getter]
    fn closed(&self, py: Python<'_>) -> bool {
        py.detach(|| lock(&self.0).is_none())
    }
    fn readable(&self, py: Python<'_>) -> bool {
        !self.closed(py)
    }
    fn seekable(&self, py: Python<'_>) -> bool {
        !self.closed(py)
    }
    fn writable(&self) -> bool {
        false
    }
    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }
    fn __exit__(
        &self,
        py: Python<'_>,
        _ty: &Bound<'_, PyAny>,
        _value: &Bound<'_, PyAny>,
        _tb: &Bound<'_, PyAny>,
    ) {
        self.close(py);
    }
}

#[pyfunction]
fn wrap_data_source(py: Python<'_>, source: Py<PyAny>) -> NativeSource {
    NativeSource(Arc::new(PythonSource(
        source,
        pyo3_async_runtimes::TaskLocals::with_running_loop(py)
            .and_then(|v| v.copy_context(py))
            .ok(),
    )))
}
pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    #[cfg(feature = "capi")]
    let registry = fsspec_data_sys::use_shared_registry().map_err(py_error)?;
    #[cfg(not(feature = "capi"))]
    let registry = registry_abi::export_registry();
    registry_abi::set_discovery(Arc::new(|kind, name, key| {
        crate::attach_callback(|py| {
            match kind {
                "source" | "sink" => py
                    .import("fsspec_data.registration")?
                    .getattr("_discover")?
                    .call1((kind, name)),
                "codec" => py
                    .import("fsspec_data.interchange")?
                    .getattr("DEFAULT_REGISTRY")?
                    .call_method1("_discover", (name,)),
                "format" | "provider" => py
                    .import("fsspec_data.schema")?
                    .getattr("DEFAULT_SCHEMA_RESOLVERS")?
                    .call_method1("_discover", (kind, name)),
                "converter" => py
                    .import("fsspec_data.converters")?
                    .getattr("DEFAULT_CONVERTERS")?
                    .call_method0("load_entry_points"),
                "renderer" => py
                    .import("fsspec_data.renderers")?
                    .getattr("DEFAULT_VIEW_RENDERERS")?
                    .call_method1("_discover", (name, key)),
                _ => {
                    return Err(pyo3::exceptions::PyValueError::new_err(
                        "unknown registry kind",
                    ))
                }
            }
            .map(|_| ())
        })
        .map_err(error)
    }))
    .map_err(py_error)?;
    m.add_function(wrap_pyfunction!(register_data_factory, m)?)?;
    m.add_function(wrap_pyfunction!(wrap_data_source, m)?)?;
    m.add_function(wrap_pyfunction!(data_protocols, m)?)?;
    m.add_function(wrap_pyfunction!(data_storage_options_schema, m)?)?;
    m.add_function(wrap_pyfunction!(python_data_factory, m)?)?;
    m.add_function(wrap_pyfunction!(open_registered_source, m)?)?;
    m.add_function(wrap_pyfunction!(open_registered_sink, m)?)?;
    m.add(
        "_registry_v1",
        PyCapsule::new_with_value(m.py(), registry, c"fsspec_data.registry.v1")?,
    )?;
    Ok(())
}
