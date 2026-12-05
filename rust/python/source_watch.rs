use super::registration::{error, py_error};
use arrow::{array::RecordBatch, datatypes::Schema, pyarrow::PyArrowType};
use fsspec_data::{source_watch::CancelRelay, *};
use pyo3::{exceptions::PyStopIteration, prelude::*, types::PyDict};
use std::sync::Mutex;

pub(super) fn python_watch(
    source: &Py<PyAny>,
    path: &str,
    request: WatchRequest,
    cancellation: CancellationToken,
) -> Result<WatchStream> {
    request.validate()?;
    let object = crate::attach_callback(|py| -> PyResult<_> {
        let options = py
            .import("fsspec_data.source_watch")?
            .getattr("WatchRequest")?
            .call_method1("from_json", (serde_json::to_string(&request).unwrap(),))?;
        let kwargs = PyDict::new(py);
        kwargs.set_item("request", options)?;
        Ok(source
            .bind(py)
            .call_method("watch", (path,), Some(&kwargs))?
            .unbind())
    })
    .map_err(error)?;
    let mut reader = PythonWatch {
        object,
        _relay: None,
        closed: false,
    };
    let (schema, position) = crate::attach_callback(|py| -> PyResult<_> {
        let object = reader.object.bind(py);
        let schema: PyArrowType<Schema> = object.getattr("schema")?.extract()?;
        let position: String = object
            .getattr("position")?
            .call_method0("to_json")?
            .extract()?;
        Ok((schema.0, position))
    })
    .map_err(error)?;
    let remote = crate::attach_callback(|py| reader.object.clone_ref(py));
    reader._relay = Some(CancelRelay::new(cancellation.clone(), move || {
        crate::attach_callback(|py| {
            let _ = remote.bind(py).call_method0("cancel");
        });
    })?);
    WatchStream::new(
        std::sync::Arc::new(schema),
        Box::new(reader),
        serde_json::from_str(&position)?,
        request,
        cancellation,
    )
}
struct PythonWatch {
    object: Py<PyAny>,
    _relay: Option<CancelRelay>,
    closed: bool,
}
impl WatchReader for PythonWatch {
    fn next(&mut self) -> Result<WatchEvent> {
        crate::attach_callback(|py| -> PyResult<_> {
            let object = self.object.bind(py);
            match object.call_method0("__next__") {
                Ok(item) => {
                    let batch: PyArrowType<RecordBatch> = item.getattr("batch")?.extract()?;
                    let position: String = item
                        .getattr("position")?
                        .call_method0("to_json")?
                        .extract()?;
                    Ok(WatchEvent::Batch(SourceWatchBatch {
                        batch: batch.0,
                        position: serde_json::from_str(&position)
                            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?,
                    }))
                }
                Err(e) if e.is_instance_of::<PyStopIteration>(py) => {
                    let end: String = object.getattr("end_reason")?.extract()?;
                    Ok(WatchEvent::End(
                        serde_json::from_value(serde_json::Value::String(end))
                            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?,
                    ))
                }
                Err(e) => Err(e),
            }
        })
        .map_err(error)
    }
    fn close(&mut self) -> Result<()> {
        if !self.closed {
            self.closed = true;
            crate::attach_callback(|py| self.object.bind(py).call_method0("close").map(|_| ()))
                .map_err(error)?;
        }
        Ok(())
    }
}
impl Drop for PythonWatch {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
#[pyclass]
pub(super) struct NativeSourceWatch {
    stream: Mutex<WatchStream>,
    cancellation: CancellationToken,
}
impl NativeSourceWatch {
    pub fn new(stream: WatchStream) -> Self {
        Self {
            cancellation: stream.cancellation_token(),
            stream: Mutex::new(stream),
        }
    }
}
#[pymethods]
impl NativeSourceWatch {
    #[getter]
    fn schema(&self, py: Python<'_>) -> PyResult<PyArrowType<Schema>> {
        py.detach(|| {
            Ok(PyArrowType(
                self.stream.lock().unwrap().schema.as_ref().clone(),
            ))
        })
    }
    #[getter]
    fn position(&self, py: Python<'_>) -> PyResult<String> {
        py.detach(|| {
            serde_json::to_string(self.stream.lock().unwrap().position())
                .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
        })
    }
    #[getter]
    fn end_reason(&self, py: Python<'_>) -> PyResult<Option<String>> {
        py.detach(|| {
            Ok(self.stream.lock().unwrap().end_reason().map(|v| {
                serde_json::to_value(v)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string()
            }))
        })
    }
    fn next_batch(&self, py: Python<'_>) -> PyResult<Option<(PyArrowType<RecordBatch>, String)>> {
        py.detach(|| {
            self.stream
                .lock()
                .unwrap()
                .next()
                .transpose()
                .and_then(|item| {
                    item.map(|i| Ok((PyArrowType(i.batch), serde_json::to_string(&i.position)?)))
                        .transpose()
                })
        })
        .map_err(py_error)
    }
    fn cancel(&self) {
        self.cancellation.cancel();
    }
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        self.cancellation.cancel();
        py.detach(|| self.stream.lock().unwrap().close())
            .map_err(py_error)
    }
}
