use super::registration::{py_error, NativeSource};
use arrow::{
    array::{make_array, ArrayData, RecordBatch},
    pyarrow::PyArrowType,
};
use fsspec_data::{ArrayBlock, ArrayInfo, ArrayReadOptions, ZarrDataSource};
use pyo3::prelude::*;
use std::sync::Arc;
fn json_error(e: serde_json::Error) -> PyErr {
    pyo3::exceptions::PyValueError::new_err(e.to_string())
}
#[pyclass]
pub(super) struct NativeArrayBlock(pub ArrayBlock);
#[pymethods]
impl NativeArrayBlock {
    #[getter]
    fn info(&self) -> String {
        serde_json::to_string(self.0.info()).unwrap()
    }
    #[getter]
    fn values(&self) -> PyArrowType<ArrayData> {
        PyArrowType(self.0.values().to_data())
    }
    fn to_tensor(&self, py: Python<'_>) -> PyResult<PyArrowType<RecordBatch>> {
        py.detach(|| self.0.to_tensor())
            .map(PyArrowType)
            .map_err(py_error)
    }
    fn to_table(&self, py: Python<'_>) -> PyResult<PyArrowType<RecordBatch>> {
        py.detach(|| self.0.to_table())
            .map(PyArrowType)
            .map_err(py_error)
    }
    fn select(
        &self,
        py: Python<'_>,
        selection: &str,
        max_elements: usize,
        max_bytes: usize,
    ) -> PyResult<Self> {
        let selection = serde_json::from_str(selection).map_err(json_error)?;
        py.detach(|| {
            self.0.select(
                &selection,
                ArrayReadOptions {
                    max_elements,
                    max_bytes,
                },
            )
        })
        .map(Self)
        .map_err(py_error)
    }
}
#[pyfunction]
fn array_info_validate(info: &str) -> PyResult<()> {
    serde_json::from_str::<ArrayInfo>(info)
        .map_err(json_error)?
        .validate()
        .map_err(py_error)
}
#[pyfunction]
fn array_block(
    py: Python<'_>,
    info: &str,
    values: PyArrowType<ArrayData>,
) -> PyResult<NativeArrayBlock> {
    let info = serde_json::from_str(info).map_err(json_error)?;
    py.detach(|| ArrayBlock::new(info, make_array(values.0)))
        .map(NativeArrayBlock)
        .map_err(py_error)
}
#[pyfunction]
fn array_from_tensor(
    py: Python<'_>,
    batch: PyArrowType<RecordBatch>,
) -> PyResult<NativeArrayBlock> {
    py.detach(|| ArrayBlock::from_tensor(&batch.0))
        .map(NativeArrayBlock)
        .map_err(py_error)
}
#[pyfunction]
#[pyo3(signature=(batch,dimensions,value))]
fn array_from_table(
    py: Python<'_>,
    batch: PyArrowType<RecordBatch>,
    dimensions: Option<Vec<String>>,
    value: &str,
) -> PyResult<NativeArrayBlock> {
    py.detach(|| match dimensions {
        None => ArrayBlock::from_table(&batch.0),
        Some(dims) => ArrayBlock::from_coordinate_table(&batch.0, &dims, value),
    })
    .map(NativeArrayBlock)
    .map_err(py_error)
}
#[pyfunction]
fn zarr_source(source: PyRef<'_, NativeSource>, root: String) -> PyResult<NativeSource> {
    Ok(NativeSource(Arc::new(
        ZarrDataSource::new(source.0.clone(), root).map_err(py_error)?,
    )))
}
pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(array_info_validate, m)?)?;
    m.add_function(wrap_pyfunction!(array_block, m)?)?;
    m.add_function(wrap_pyfunction!(array_from_tensor, m)?)?;
    m.add_function(wrap_pyfunction!(array_from_table, m)?)?;
    m.add_function(wrap_pyfunction!(zarr_source, m)?)?;
    Ok(())
}
