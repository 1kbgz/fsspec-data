use super::{to_python_error, NativeBatchStream, PythonBatches};
use arrow::{datatypes::Schema, pyarrow::PyArrowType};
use fsspec_data::{
    CancellationToken, DecodedStream, FilterPlan, InterchangeError, ParquetCodec, ScanRequest,
    StreamOptions,
};
use pyo3::prelude::*;
use std::{io, sync::Arc};

fn request(json: &str) -> PyResult<ScanRequest> {
    serde_json::from_str(json).map_err(|e| to_python_error(InterchangeError::Json(e)))
}

#[pyfunction]
fn validate_scan_request(json: &str) -> PyResult<String> {
    serde_json::to_string(&request(json)?).map_err(|e| to_python_error(InterchangeError::Json(e)))
}

#[pyfunction]
fn plan_scan_filter(py: Python<'_>, json: &str, accepts: Py<PyAny>) -> PyResult<String> {
    let failure = std::cell::RefCell::new(None);
    let plan = request(json)?
        .filter
        .map_or_else(FilterPlan::default, |filter| {
            filter.partition(&|expression| {
                if failure.borrow().is_some() {
                    return false;
                }
                let result = serde_json::to_string(expression)
                    .map_err(|e| to_python_error(InterchangeError::Json(e)))
                    .and_then(|json| accepts.call1(py, (json,))?.extract::<bool>(py));
                match result {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        *failure.borrow_mut() = Some(error);
                        false
                    }
                }
            })
        });
    if let Some(error) = failure.into_inner() {
        return Err(error);
    }
    serde_json::to_string(&plan).map_err(|e| to_python_error(InterchangeError::Json(e)))
}

#[pyfunction]
fn validate_scan_schema(schema: PyArrowType<Schema>, json: &str) -> PyResult<()> {
    request(json)?.validate(&schema.0).map_err(to_python_error)
}

#[pyfunction]
fn filter_batches(
    schema: PyArrowType<Schema>,
    batches: Py<PyAny>,
    json: &str,
    batch_size: usize,
    row_limit: Option<usize>,
    byte_limit: Option<usize>,
) -> PyResult<(PyArrowType<Schema>, NativeBatchStream)> {
    let request = request(json)?;
    let cancellation = CancellationToken::new();
    let stream = DecodedStream::new(
        Arc::new(schema.0),
        Box::new(PythonBatches { source: batches }),
        StreamOptions {
            batch_size,
            row_limit: None,
            byte_limit: None,
        },
        cancellation.clone(),
    )
    .map_err(to_python_error)?;
    let stream = request
        .apply(
            stream,
            StreamOptions {
                batch_size,
                row_limit,
                byte_limit,
            },
            cancellation,
        )
        .map_err(to_python_error)?;
    Ok((
        PyArrowType(stream.schema.as_ref().clone()),
        NativeBatchStream::new(stream),
    ))
}

#[pyfunction]
fn scan_parquet_ranges(
    py: Python<'_>,
    fetch: Py<PyAny>,
    json: &str,
    batch_size: usize,
    row_limit: Option<usize>,
    byte_limit: Option<usize>,
) -> PyResult<(PyArrowType<Schema>, NativeBatchStream)> {
    let request = request(json)?;
    let stream = py
        .detach(|| {
            ParquetCodec.decode_ranges_request(
                move |ranges| {
                    crate::attach_callback(|py| {
                        let ranges: Vec<_> = ranges
                            .iter()
                            .map(|range| (range.start, range.end))
                            .collect();
                        fetch.call1(py, (ranges,))?.extract::<Vec<Vec<u8>>>(py)
                    })
                    .map_err(|error: PyErr| InterchangeError::Io(io::Error::other(error)))
                },
                &request,
                StreamOptions {
                    batch_size,
                    row_limit,
                    byte_limit,
                },
                CancellationToken::new(),
            )
        })
        .map_err(to_python_error)?;
    Ok((
        PyArrowType(stream.schema.as_ref().clone()),
        NativeBatchStream::new(stream),
    ))
}

pub fn register(m: &Bound<PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(validate_scan_request, m)?)?;
    m.add_function(wrap_pyfunction!(plan_scan_filter, m)?)?;
    m.add_function(wrap_pyfunction!(filter_batches, m)?)?;
    m.add_function(wrap_pyfunction!(validate_scan_schema, m)?)?;
    m.add_function(wrap_pyfunction!(scan_parquet_ranges, m)?)?;
    Ok(())
}

pub(super) fn scan_request(
    json: Option<&str>,
    columns: Option<Vec<String>>,
    row_offset: usize,
) -> PyResult<ScanRequest> {
    match json {
        Some(json) => request(json),
        None => Ok(ScanRequest {
            columns,
            row_offset,
            filter: None,
        }),
    }
}
