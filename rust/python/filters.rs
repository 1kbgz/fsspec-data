use super::{to_python_error, NativeBatchStream, PythonBatches};
use arrow::{datatypes::Schema, pyarrow::PyArrowType};
use fsspec_data::{
    CancellationToken, DecodedStream, InterchangeError, ParquetCodec, ScanRequest, StreamOptions,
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
                    Python::attach(|py| {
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
    m.add_function(wrap_pyfunction!(filter_batches, m)?)?;
    m.add_function(wrap_pyfunction!(validate_scan_schema, m)?)?;
    m.add_function(wrap_pyfunction!(scan_parquet_ranges, m)?)?;
    Ok(())
}
