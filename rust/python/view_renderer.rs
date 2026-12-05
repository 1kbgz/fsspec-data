use super::{registration::error, to_python_error};
use ::fsspec_data::*;
use pyo3::{
    prelude::*,
    types::{PyBytes, PyDict, PyString},
};
use serde_json::Value;
use std::sync::Arc;

struct PythonRenderer(Py<PyAny>);
impl ViewRenderer for PythonRenderer {
    fn render(&self, value: &Value) -> Result<Vec<u8>> {
        crate::attach_callback(|py| {
            let value = py
                .import("json")?
                .call_method1("loads", (value.to_string(),))?;
            let output = self.0.bind(py).call1((value,))?;
            Ok(output.cast::<PyBytes>()?.as_bytes().to_vec())
        })
        .map_err(error)
    }
}
#[pyclass]
struct NativeViewRenderer(Arc<dyn ViewRenderer>);
#[pymethods]
impl NativeViewRenderer {
    fn __call__<'py>(
        &self,
        py: Python<'py>,
        value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let kwargs = PyDict::new(py);
        kwargs.set_item("default", py.get_type::<PyString>())?;
        let json: String = py
            .import("json")?
            .call_method("dumps", (value,), Some(&kwargs))?
            .extract()?;
        let value = serde_json::from_str(&json)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        self.0
            .render(&value)
            .map(|bytes| PyBytes::new(py, &bytes))
            .map_err(to_python_error)
    }
}
#[pyclass]
struct NativeViewRendererRegistry(Arc<ViewRendererRegistry>);
#[pymethods]
impl NativeViewRendererRegistry {
    #[new]
    fn new(shared: bool) -> Self {
        Self(if shared {
            DEFAULT_VIEW_RENDERERS.clone()
        } else {
            Arc::new(ViewRendererRegistry::new())
        })
    }
    fn register(
        &self,
        facet: &str,
        name: &str,
        renderer: Py<PyAny>,
        replace: bool,
    ) -> PyResult<()> {
        self.0
            .register(facet, name, PythonRenderer(renderer), replace)
            .map_err(to_python_error)
    }
    fn registered(&self, facet: &str, name: &str) -> PyResult<bool> {
        self.0
            .registered(facet, name)
            .map(|r| r.is_some())
            .map_err(to_python_error)
    }
    fn get(&self, facet: &str, name: &str) -> PyResult<Option<NativeViewRenderer>> {
        self.0
            .get(facet, name)
            .map(|r| r.map(NativeViewRenderer))
            .map_err(to_python_error)
    }
    fn names(&self) -> PyResult<Vec<(String, String)>> {
        self.0.names().map_err(to_python_error)
    }
}
pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<NativeViewRendererRegistry>()?;
    DEFAULT_VIEW_RENDERERS.set_discovery(Arc::new(|facet, name| {
        crate::attach_callback(|py| {
            py.import("fsspec_data.renderers")?
                .getattr("DEFAULT_VIEW_RENDERERS")?
                .call_method1("_discover", (facet, name))
                .map(|_| ())
        })
        .map_err(error)
    }));
    Ok(())
}
