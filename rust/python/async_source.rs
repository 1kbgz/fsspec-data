use super::{async_parquet::scan_error, registration::error};
use arrow::{array::RecordBatch, datatypes::Schema, pyarrow::PyArrowType};
use fsspec_data::{
    AsyncBatchReader, AsyncSourceStream, CancellationToken, DataSource, Result, ScanRequest,
    SourceScanOptions, StreamOptions,
};
use futures::future::BoxFuture;
use pyo3::{exceptions::PyRuntimeError, prelude::*};
use pyo3_async_runtimes::TaskLocals;
use std::sync::Arc;

struct CancelOnDrop(Option<CancellationToken>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = &self.0 {
            token.cancel();
        }
    }
}

#[pyclass]
struct NativeAsyncSourceStream {
    stream: Arc<tokio::sync::Mutex<AsyncSourceStream>>,
    cancellation: CancellationToken,
}
#[pymethods]
impl NativeAsyncSourceStream {
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = self.stream.clone();
        let mut guard = CancelOnDrop(Some(self.cancellation.clone()));
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let result = stream.lock().await.next().await.map_err(scan_error);
            guard.0.take();
            result.map(|v| v.map(PyArrowType::<RecordBatch>))
        })
    }
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.cancellation.cancel();
        let stream = self.stream.clone();
        let cleanup = pyo3_async_runtimes::tokio::get_runtime()
            .spawn(async move { stream.lock().await.close().await.map_err(scan_error) });
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            cleanup
                .await
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?
        })
    }
}
impl Drop for NativeAsyncSourceStream {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn open<'py>(
    py: Python<'py>,
    source: Arc<dyn DataSource>,
    path: String,
    request: &str,
    batch_size: usize,
    row_limit: Option<usize>,
    byte_limit: Option<usize>,
    max_batch_bytes: usize,
    timeout: Option<f64>,
) -> PyResult<Bound<'py, PyAny>> {
    let request = super::filters::scan_request(Some(request), None, 0)?;
    let deadline = super::async_tables::options(max_batch_bytes, 1, timeout)?.deadline;
    let options = SourceScanOptions {
        stream: StreamOptions {
            batch_size,
            row_limit,
            byte_limit,
        },
        max_batch_bytes,
        deadline,
    };
    options.validate().map_err(scan_error)?;
    let token = CancellationToken::new();
    let mut guard = CancelOnDrop(Some(token.clone()));
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let stream = source
            .scan_async(path, request, options, token.clone())
            .await
            .map_err(scan_error)?;
        let schema = PyArrowType(stream.schema.as_ref().clone());
        let native = NativeAsyncSourceStream {
            stream: Arc::new(tokio::sync::Mutex::new(stream)),
            cancellation: token,
        };
        guard.0.take();
        Ok((schema, native))
    })
}

pub(super) struct PythonReader {
    provider: Arc<Py<PyAny>>,
    locals: TaskLocals,
    closed: bool,
}
impl PythonReader {
    pub(super) fn new(provider: Py<PyAny>, locals: TaskLocals) -> Self {
        Self {
            provider: Arc::new(provider),
            locals,
            closed: false,
        }
    }
    pub(super) fn call(
        &self,
        name: &str,
    ) -> PyResult<impl std::future::Future<Output = PyResult<Py<PyAny>>> + Send> {
        crate::attach_callback(|py| {
            pyo3_async_runtimes::into_future_with_locals(
                &self.locals,
                self.provider.bind(py).call_method0(name)?,
            )
        })
    }
}
impl AsyncBatchReader for PythonReader {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<RecordBatch>>> {
        Box::pin(async move {
            let result = self.call("_next").map_err(error)?.await.map_err(error)?;
            crate::attach_callback(|py| {
                if result.is_none(py) {
                    Ok(None)
                } else {
                    result
                        .extract::<PyArrowType<RecordBatch>>(py)
                        .map(|v| Some(v.0))
                }
            })
            .map_err(error)
        })
    }
    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if !self.closed {
                self.call("_close").map_err(error)?.await.map_err(error)?;
                self.closed = true;
            }
            Ok(())
        })
    }
}
impl Drop for PythonReader {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if let Ok(future) = self.call("_close") {
            pyo3_async_runtimes::tokio::get_runtime().spawn(async move {
                let _ = future.await;
            });
        }
    }
}
pub(super) async fn python_scan(
    source: &Py<PyAny>,
    locals: Option<TaskLocals>,
    path: String,
    request: ScanRequest,
    options: SourceScanOptions,
    cancellation: CancellationToken,
) -> Result<AsyncSourceStream> {
    options.validate()?;
    let reader = crate::attach_callback(|py| -> PyResult<PythonReader> {
        let locals = match source.bind(py).getattr("asyncio_loop") {
            Ok(event_loop) => TaskLocals::new(event_loop).copy_context(py)?,
            Err(_) => locals.ok_or_else(|| {
                PyRuntimeError::new_err(
                    "async provider requires asyncio_loop or registration on its running loop",
                )
            })?,
        };
        let remaining = options.deadline.map(|t| {
            t.saturating_duration_since(std::time::Instant::now())
                .as_secs_f64()
        });
        let provider = py
            .import("fsspec_data.async_scan")?
            .getattr("_AsyncSourceProvider")?
            .call1((
                source,
                path,
                serde_json::to_string(&request).unwrap(),
                options.stream.batch_size,
                options.stream.row_limit,
                options.stream.byte_limit,
                options.max_batch_bytes,
                remaining,
            ))?
            .unbind();
        Ok(PythonReader {
            provider: Arc::new(provider),
            locals,
            closed: false,
        })
    })
    .map_err(error)?;
    let schema = reader.call("_open").map_err(error)?.await.map_err(error)?;
    let schema = crate::attach_callback(|py| schema.extract::<PyArrowType<Schema>>(py))
        .map_err(error)?
        .0;
    AsyncSourceStream::new(Arc::new(schema), Box::new(reader), options, cancellation)
}
