use super::{async_parquet::scan_error, registration::error};
use arrow::{array::RecordBatch, datatypes::Schema, pyarrow::PyArrowType};
use fsspec_data::{
    AsyncWatchReader, AsyncWatchStream, CancellationToken, DataSource, Result, SourcePosition,
    SourceWatchBatch, WatchEvent, WatchRequest,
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
struct NativeAsyncSourceWatch {
    stream: Arc<tokio::sync::Mutex<AsyncWatchStream>>,
    cancellation: CancellationToken,
}
#[pymethods]
impl NativeAsyncSourceWatch {
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = self.stream.clone();
        let mut guard = CancelOnDrop(Some(self.cancellation.clone()));
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut stream = stream.lock().await;
            let item = stream.next().await.map_err(scan_error)?;
            let end = stream.end_reason().map(|end| {
                serde_json::to_value(end)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned()
            });
            let item = item.map(|v| {
                (
                    PyArrowType(v.batch),
                    serde_json::to_string(&v.position).unwrap(),
                )
            });
            guard.0.take();
            Ok((item, end))
        })
    }
    fn cancel(&self) {
        self.cancellation.cancel();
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
impl Drop for NativeAsyncSourceWatch {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

pub(super) fn open<'py>(
    py: Python<'py>,
    source: Arc<dyn DataSource>,
    path: String,
    request: &str,
    timeout: Option<f64>,
) -> PyResult<Bound<'py, PyAny>> {
    let request: WatchRequest = serde_json::from_str(request)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    request.validate().map_err(scan_error)?;
    let deadline = super::async_tables::options(request.max_batch_bytes, 1, timeout)?.deadline;
    let token = CancellationToken::new();
    let mut guard = CancelOnDrop(Some(token.clone()));
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let stream = AsyncWatchStream::open(source, path, request, deadline, token.clone())
            .await
            .map_err(scan_error)?;
        let schema = PyArrowType(stream.schema.as_ref().clone());
        let position = serde_json::to_string(stream.position()).unwrap();
        let native = NativeAsyncSourceWatch {
            stream: Arc::new(tokio::sync::Mutex::new(stream)),
            cancellation: token,
        };
        guard.0.take();
        Ok((schema, position, native))
    })
}

struct PythonReader {
    provider: Arc<Py<PyAny>>,
    locals: TaskLocals,
    closed: bool,
}
impl PythonReader {
    fn call(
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
impl AsyncWatchReader for PythonReader {
    fn next(&mut self) -> BoxFuture<'_, Result<WatchEvent>> {
        Box::pin(async move {
            let result = self.call("_next").map_err(error)?.await.map_err(error)?;
            crate::attach_callback(|py| -> PyResult<WatchEvent> {
                let (item, end): (Option<Py<PyAny>>, Option<String>) = result.extract(py)?;
                if let Some(item) = item {
                    let batch = item
                        .bind(py)
                        .getattr("batch")?
                        .extract::<PyArrowType<RecordBatch>>()?
                        .0;
                    let position = item
                        .bind(py)
                        .getattr("position")?
                        .call_method0("to_json")?
                        .extract::<String>()?;
                    Ok(WatchEvent::Batch(SourceWatchBatch {
                        batch,
                        position: serde_json::from_str(&position)
                            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?,
                    }))
                } else {
                    Ok(WatchEvent::End(
                        serde_json::from_value(serde_json::json!(end))
                            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?,
                    ))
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
pub(super) async fn python_watch(
    source: &Py<PyAny>,
    locals: Option<TaskLocals>,
    path: String,
    request: WatchRequest,
    deadline: Option<std::time::Instant>,
    cancellation: CancellationToken,
) -> Result<AsyncWatchStream> {
    request.validate()?;
    let reader = crate::attach_callback(|py| -> PyResult<PythonReader> {
        let locals = match source.bind(py).getattr("asyncio_loop") {
            Ok(event_loop) => TaskLocals::new(event_loop).copy_context(py)?,
            Err(_) => locals.ok_or_else(|| {
                PyRuntimeError::new_err(
                    "async provider requires asyncio_loop or registration on its running loop",
                )
            })?,
        };
        let remaining = deadline.map(|t| {
            t.saturating_duration_since(std::time::Instant::now())
                .as_secs_f64()
        });
        let provider = py
            .import("fsspec_data.async_watch")?
            .getattr("_AsyncWatchProvider")?
            .call1((
                source,
                path,
                serde_json::to_string(&request).unwrap(),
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
    let opened = reader.call("_open").map_err(error)?.await.map_err(error)?;
    let (schema, position) = crate::attach_callback(|py| -> PyResult<_> {
        let (schema, position): (PyArrowType<Schema>, String) = opened.extract(py)?;
        let position: SourcePosition = serde_json::from_str(&position)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        Ok((Arc::new(schema.0), position))
    })
    .map_err(error)?;
    AsyncWatchStream::new(
        schema,
        Box::new(reader),
        position,
        request,
        deadline,
        cancellation,
    )
}
