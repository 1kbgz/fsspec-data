use super::{
    lock,
    registration::{error, PythonBatches},
    NativeBatchStream,
};
use ::fsspec_data::*;
use arrow::{
    array::RecordBatch,
    datatypes::{Schema, SchemaRef},
    ipc::{reader::StreamReader, writer::StreamWriter},
    pyarrow::PyArrowType,
};
use pyo3::{
    prelude::*,
    types::{PyBytes, PyDict},
};
use std::{
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
};

#[pyclass]
pub(super) struct NativeCodecRegistry(CodecRegistry);
#[pymethods]
impl NativeCodecRegistry {
    #[new]
    fn new() -> Self {
        Self(CodecRegistry::with_builtins())
    }
}
fn registry(value: Option<&NativeCodecRegistry>) -> &CodecRegistry {
    value.map_or(&DEFAULT_REGISTRY, |r| &r.0)
}
#[pyclass]
pub(super) struct NativeCodec(Arc<dyn Codec>);
pub(super) fn get(value: Option<&NativeCodec>, name: &str) -> Result<Arc<dyn Codec>> {
    match value {
        Some(codec) => Ok(codec.0.clone()),
        None => DEFAULT_REGISTRY.get(name),
    }
}
#[pyfunction]
#[pyo3(signature = (registry, name, options="{}"))]
fn select_codec(
    registry: Option<&NativeCodecRegistry>,
    name: &str,
    options: &str,
) -> PyResult<(NativeCodec, String, bool)> {
    let options: CodecOptions = serde_json::from_str(options)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    let codec = self::registry(registry)
        .get_with_options(name, &options)
        .map_err(super::to_python_error)?;
    let builtin = codec.is_builtin();
    let mut descriptor = serde_json::to_value(codec.descriptor())
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    descriptor["encoding"] = serde_json::to_value(codec.encoding())
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    let descriptor = serde_json::to_string(&descriptor)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    Ok((NativeCodec(codec), descriptor, builtin))
}
#[pyfunction]
fn register_codec(
    registry: Option<&NativeCodecRegistry>,
    descriptor: &str,
    implementation: Py<PyAny>,
    replace: bool,
) -> PyResult<()> {
    let descriptor: CodecDescriptor = serde_json::from_str(descriptor)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    let codec = PythonCodec {
        descriptor,
        options: CodecOptions::new(),
        implementation: Arc::new(implementation),
    };
    self::registry(registry)
        .register(codec, replace)
        .map_err(super::to_python_error)
}
#[pyfunction]
fn codec_descriptors(registry: Option<&NativeCodecRegistry>) -> PyResult<String> {
    serde_json::to_string(
        &self::registry(registry)
            .descriptors()
            .map_err(super::to_python_error)?,
    )
    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
}
#[pyfunction]
fn codec_registered(registry: Option<&NativeCodecRegistry>, name: &str) -> PyResult<bool> {
    Ok(self::registry(registry)
        .registered(name)
        .map_err(super::to_python_error)?
        .is_some())
}
#[pyfunction]
fn codec_from_path(registry: Option<&NativeCodecRegistry>, path: &str) -> PyResult<Option<String>> {
    self::registry(registry)
        .from_path(path)
        .map(|f| f.map(|f| f.as_str().to_owned()))
        .map_err(super::to_python_error)
}
struct PythonCodec {
    options: CodecOptions,
    descriptor: CodecDescriptor,
    implementation: Arc<Py<PyAny>>,
}
impl Codec for PythonCodec {
    fn options(&self) -> CodecOptions {
        self.options.clone()
    }
    fn configure(&self, options: &CodecOptions) -> Result<Arc<dyn Codec>> {
        let configured_options = options.clone();
        crate::attach_callback(|py| {
            let options = py.import("json")?.call_method1(
                "loads",
                (serde_json::to_string(options)
                    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?,),
            )?;
            let implementation = self.implementation.bind(py);
            if !implementation.hasattr("configure")? {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "codec does not support options",
                ));
            }
            let implementation = implementation
                .call_method1("configure", (options,))?
                .unbind();
            Ok(Arc::new(Self {
                descriptor: self.descriptor.clone(),
                options: configured_options,
                implementation: Arc::new(implementation),
            }) as Arc<dyn Codec>)
        })
        .map_err(|err: PyErr| {
            crate::attach_callback(|py| {
                if err.is_instance_of::<pyo3::exceptions::PyValueError>(py)
                    || err.is_instance_of::<pyo3::exceptions::PyTypeError>(py)
                {
                    fsspec_rs::FsError::InvalidArgument(err.to_string()).into()
                } else {
                    error(err)
                }
            })
        })
    }
    fn format(&self) -> DataFormat {
        DataFormat::new(&self.descriptor.name)
            .unwrap_or_else(|_| DataFormat::Named(self.descriptor.name.clone()))
    }
    fn descriptor(&self) -> CodecDescriptor {
        self.descriptor.clone()
    }
    fn capabilities(&self) -> CodecCapabilities {
        self.descriptor.capabilities
    }
    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        if !self.capabilities().encode {
            return Err(InterchangeError::CodecWriterNotSupported(
                self.descriptor.name.clone(),
            ));
        }
        let writer = StreamWriter::try_new(tempfile::tempfile()?, schema.as_ref())?;
        Ok(Box::new(PythonEncoder {
            writer,
            schema,
            output,
            implementation: self.implementation.clone(),
        }))
    }
    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader(Box::new(Cursor::new(data)), schema, options, cancellation)
    }
    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        if !self.capabilities().decode {
            return Err(InterchangeError::CodecNotRegistered(format!(
                "{} does not decode",
                self.descriptor.name
            )));
        }
        if cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        let (schema, batches) = crate::attach_callback(|py| {
            let kwargs = PyDict::new(py);
            kwargs.set_item("schema", schema.map(|s| PyArrowType(s.as_ref().clone())))?;
            kwargs.set_item("batch_size", options.batch_size)?;
            kwargs.set_item("row_limit", options.row_limit)?;
            kwargs.set_item("byte_limit", options.byte_limit)?;
            let reader = Py::new(py, CodecInput(Mutex::new(reader)))?;
            let stream = self.implementation.bind(py).call_method(
                "iter_batches",
                (reader,),
                Some(&kwargs),
            )?;
            let schema = stream
                .getattr("schema")?
                .extract::<PyArrowType<Schema>>()?
                .0;
            Ok::<_, PyErr>((Arc::new(schema), stream.try_iter()?.into_any().unbind()))
        })
        .map_err(error)?;
        DecodedStream::new(
            schema,
            Box::new(PythonBatches(batches)),
            options,
            cancellation,
        )
    }
    fn infer_schema(
        &self,
        sample: &[u8],
        max_records: Option<usize>,
        truncated: bool,
    ) -> Result<SchemaRef> {
        if !self.capabilities().infers_schema {
            return Err(InterchangeError::SchemaInferenceNotSupported(
                self.descriptor.name.clone(),
            ));
        }
        crate::attach_callback(|py| {
            let kwargs = PyDict::new(py);
            kwargs.set_item("max_records", max_records)?;
            kwargs.set_item("truncated", truncated)?;
            let schema = self
                .implementation
                .bind(py)
                .call_method("infer_schema", (PyBytes::new(py, sample),), Some(&kwargs))?
                .extract::<PyArrowType<Schema>>()?
                .0;
            Ok::<_, PyErr>(Arc::new(schema))
        })
        .map_err(error)
    }
}
struct PythonEncoder {
    writer: StreamWriter<File>,
    schema: SchemaRef,
    output: Box<dyn Write + Send>,
    implementation: Arc<Py<PyAny>>,
}
impl CodecWriter for PythonEncoder {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        self.writer.write(batch)?;
        Ok(())
    }
    fn finish(self: Box<Self>) -> Result<()> {
        let Self {
            mut writer,
            schema,
            output,
            implementation,
        } = *self;
        writer.finish()?;
        let mut file = writer.into_inner()?;
        file.rewind()?;
        let reader = StreamReader::try_new(file, None)?;
        let stream = DecodedStream::new(
            schema.clone(),
            Box::new(reader.map(|b| b.map_err(Into::into))),
            StreamOptions::default(),
            CancellationToken::new(),
        )?;
        crate::attach_callback(|py| {
            let batches = Py::new(py, NativeBatchStream::new(stream))?;
            let state = Arc::new(Mutex::new(Some(output)));
            let output = Py::new(py, CodecOutput(state.clone()))?;
            let kwargs = PyDict::new(py);
            kwargs.set_item("schema", PyArrowType(schema.as_ref().clone()))?;
            let result = implementation
                .bind(py)
                .call_method(
                    "encode_batches_to",
                    (batches, output.clone_ref(py)),
                    Some(&kwargs),
                )
                .map(|_| ());
            // Invalidate a retained output after the encode call, including on error.
            py.detach(|| {
                drop(lock(&state).take());
            });
            result
        })
        .map_err(error)
    }
}
#[pyclass]
struct CodecInput(Mutex<Box<dyn CodecReader>>);
#[pymethods]
impl CodecInput {
    #[pyo3(signature = (size=-1))]
    fn read<'py>(&self, py: Python<'py>, size: i64) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = py
            .detach(|| {
                let mut reader = lock(&self.0);
                let mut bytes = Vec::new();
                if size < 0 {
                    reader.read_to_end(&mut bytes)?;
                } else {
                    reader.by_ref().take(size as u64).read_to_end(&mut bytes)?;
                }
                Ok::<_, std::io::Error>(bytes)
            })
            .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))?;
        Ok(PyBytes::new(py, &bytes))
    }
    #[pyo3(signature = (offset, whence=0))]
    fn seek(&self, py: Python<'_>, offset: i64, whence: u8) -> PyResult<u64> {
        let seek = match whence {
            0 if offset >= 0 => SeekFrom::Start(offset as u64),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return Err(pyo3::exceptions::PyValueError::new_err("invalid seek")),
        };
        py.detach(|| lock(&self.0).seek(seek))
            .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))
    }
    fn tell(&self, py: Python<'_>) -> PyResult<u64> {
        self.seek(py, 0, 1)
    }
    #[getter]
    fn closed(&self) -> bool {
        false
    }
    fn readable(&self) -> bool {
        true
    }
    fn seekable(&self) -> bool {
        true
    }
}
#[pyclass]
struct CodecOutput(Arc<Mutex<Option<Box<dyn Write + Send>>>>);
#[pymethods]
impl CodecOutput {
    fn write(&self, py: Python<'_>, bytes: &[u8]) -> PyResult<usize> {
        py.detach(|| {
            let mut output = lock(&self.0);
            let output = output
                .as_mut()
                .ok_or_else(|| std::io::Error::other("codec output is closed"))?;
            output.write_all(bytes)?;
            Ok::<_, std::io::Error>(bytes.len())
        })
        .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))
    }
    fn flush(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| {
            lock(&self.0)
                .as_mut()
                .ok_or_else(|| std::io::Error::other("codec output is closed"))?
                .flush()
        })
        .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))
    }
    fn writable(&self) -> bool {
        true
    }
}
pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    DEFAULT_REGISTRY.set_discovery(Arc::new(|name| {
        crate::attach_callback(|py| {
            py.import("fsspec_data.interchange")?
                .getattr("DEFAULT_REGISTRY")?
                .call_method1("_discover", (name,))
                .map(|_| ())
        })
        .map_err(error)
    }));
    m.add_class::<NativeCodecRegistry>()?;
    m.add_class::<NativeCodec>()?;
    m.add_function(wrap_pyfunction!(select_codec, m)?)?;
    m.add_function(wrap_pyfunction!(self::register_codec, m)?)?;
    m.add_function(wrap_pyfunction!(register_encoding, m)?)?;
    m.add_function(wrap_pyfunction!(codec_descriptors, m)?)?;
    m.add_function(wrap_pyfunction!(codec_registered, m)?)?;
    m.add_function(wrap_pyfunction!(codec_from_path, m)?)?;
    Ok(())
}

#[pyfunction]
fn register_encoding(
    registry: Option<&NativeCodecRegistry>,
    name: &str,
    encoding: &str,
    suffixes: Vec<String>,
    replace: bool,
) -> PyResult<()> {
    let encoding: Encoding = serde_json::from_str(encoding)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    self::registry(registry)
        .register_encoding(name, &encoding, suffixes, replace)
        .map_err(super::to_python_error)
}
