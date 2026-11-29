//! Strict write-side checks that leave ordinary codec reads unchanged.
use super::{to_python_error, NativeBatchStream, PythonReader};
use ::fsspec_data::{
    CancellationToken, CodecReader, DecodedStream, InterchangeError, StreamOptions,
};
use arrow::{datatypes::Schema, pyarrow::PyArrowType};
use pyo3::prelude::*;
use std::io::{self, SeekFrom};

/// Write-side JSON decoding rejects fields that the destination schema cannot store.
#[pyfunction]
fn decode_jsonl_write(
    py: Python<'_>,
    reader: Py<PyAny>,
    schema: PyArrowType<Schema>,
    batch_size: usize,
) -> PyResult<(PyArrowType<Schema>, Py<NativeBatchStream>)> {
    let schema = std::sync::Arc::new(schema.0);
    let reader = arrow::json::ReaderBuilder::new(schema.clone())
        .with_batch_size(batch_size)
        .with_strict_mode(true)
        .build(io::BufReader::new(PythonReader { source: reader }))
        .map_err(InterchangeError::from)
        .map_err(to_python_error)?;
    let stream = DecodedStream::new(
        schema.clone(),
        Box::new(reader.map(|batch| batch.map_err(InterchangeError::from))),
        StreamOptions {
            batch_size,
            ..Default::default()
        },
        CancellationToken::new(),
    )
    .map_err(to_python_error)?;
    Ok((
        PyArrowType(schema.as_ref().clone()),
        Py::new(py, NativeBatchStream::new(stream))?,
    ))
}

// Arrow Avro 60's reader accepts EOF with a partial OCF block. Validate framing
// before decoding an upload so a truncated file cannot publish a partial table.
// https://avro.apache.org/docs/1.12.0/specification/#object-container-files
fn validate_avro_container(reader: &mut dyn CodecReader) -> io::Result<()> {
    let start = reader.stream_position()?;
    let end = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(start))?;
    let header = arrow_avro::reader::read_header_info(io::BufReader::new(&mut *reader))
        .map_err(io::Error::other)?;
    reader.seek(SeekFrom::Start(start + header.header_len()))?;
    while reader.stream_position()? < end {
        let count = read_long(reader)?;
        let size = read_long(reader)?;
        if count < 0 || size < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "negative Avro block count or size",
            ));
        }
        let sync_start = reader
            .stream_position()?
            .checked_add(size as u64)
            .filter(|position| {
                end.checked_sub(*position)
                    .is_some_and(|remaining| remaining >= 16)
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete Avro block"))?;
        reader.seek(SeekFrom::Start(sync_start))?;
        let mut sync = [0; 16];
        reader.read_exact(&mut sync)?;
        if sync != header.sync() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Avro block sync marker mismatch",
            ));
        }
    }
    reader.seek(SeekFrom::Start(start))?;
    Ok(())
}

fn read_long(reader: &mut dyn CodecReader) -> io::Result<i64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        if shift == 63 && byte[0] > 1 {
            break;
        }
        value |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return Ok((value >> 1) as i64 ^ -((value & 1) as i64));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Avro block integer",
    ))
}

#[pyfunction]
fn validate_avro_write(reader: Py<PyAny>) -> PyResult<()> {
    validate_avro_container(&mut PythonReader { source: reader })
        .map_err(InterchangeError::from)
        .map_err(to_python_error)
}

pub fn register(m: &Bound<PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(decode_jsonl_write, m)?)?;
    m.add_function(wrap_pyfunction!(validate_avro_write, m)?)?;
    Ok(())
}
