use super::{registration::error, to_python_error};
use ::fsspec_data::*;
use arrow::{datatypes::Schema, pyarrow::PyArrowType};
use pyo3::{
    prelude::*,
    types::{PyBytes, PyDict},
};
use std::{collections::HashMap, sync::Arc};

fn value_json(value: &Bound<'_, PyAny>) -> PyResult<String> {
    value
        .py()
        .import("json")?
        .call_method1("dumps", (value,))?
        .extract()
}
fn string_options(value: Option<&Bound<'_, PyAny>>) -> PyResult<HashMap<String, String>> {
    value
        .map(|v| {
            serde_json::from_str(&value_json(v)?).map_err(|_| {
                pyo3::exceptions::PyTypeError::new_err(
                    "native storage/conversion options must map strings to strings",
                )
            })
        })
        .transpose()
        .map(Option::unwrap_or_default)
}
#[pyclass]
pub(super) struct NativeSchemaRegistry(Option<SchemaResolverRegistry>);
impl NativeSchemaRegistry {
    fn registry(&self) -> &SchemaResolverRegistry {
        self.0.as_ref().unwrap_or(&DEFAULT_SCHEMA_RESOLVERS)
    }
}
#[pymethods]
impl NativeSchemaRegistry {
    #[new]
    fn new(shared: bool) -> Self {
        Self((!shared).then(SchemaResolverRegistry::empty))
    }
    fn register_format(&self, name: &str, decoder: Py<PyAny>, replace: bool) -> PyResult<()> {
        let decoder = Arc::new(move |bytes: &[u8]| {
            crate::attach_callback(|py| {
                decoder
                    .bind(py)
                    .call1((PyBytes::new(py, bytes),))?
                    .extract::<PyArrowType<Schema>>()
                    .map(|s| Arc::new(s.0))
            })
            .map_err(error)
        });
        self.registry()
            .register_format(
                SchemaFormat::parse(name).map_err(to_python_error)?,
                decoder,
                replace,
            )
            .map_err(to_python_error)
    }
    fn register_provider(
        &self,
        name: &str,
        provider: Py<PyAny>,
        replace: bool,
        builtin: bool,
    ) -> PyResult<()> {
        let provider = Arc::new(PythonProvider(provider));
        if builtin {
            self.registry().register_builtin_provider(name, provider)
        } else {
            self.registry()
                .register_provider_shared(name, provider, replace)
        }
        .map_err(to_python_error)
    }
    fn registered(&self, kind: &str, name: &str) -> PyResult<bool> {
        match kind {
            "format" => self.registry().registered_format(name).map(|v| v.is_some()),
            "provider" => self
                .registry()
                .registered_provider(name)
                .map(|v| v.is_some()),
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "unknown schema registry kind",
                ))
            }
        }
        .map_err(to_python_error)
    }
    fn decoder(&self, name: &str) -> PyResult<NativeSchemaDecoder> {
        self.registry()
            .decoder(&SchemaFormat::parse(name).map_err(to_python_error)?)
            .map(NativeSchemaDecoder)
            .map_err(to_python_error)
    }
    fn provider(&self, name: &str) -> PyResult<Option<NativeSchemaProvider>> {
        self.registry()
            .provider(name)
            .map(|v| v.map(NativeSchemaProvider))
            .map_err(to_python_error)
    }
    fn names(&self, providers: bool) -> PyResult<Vec<String>> {
        if providers {
            self.registry().providers()
        } else {
            self.registry().formats()
        }
        .map_err(to_python_error)
    }
}
#[pyclass]
struct NativeSchemaDecoder(SchemaDecoder);
#[pymethods]
impl NativeSchemaDecoder {
    fn __call__(&self, data: &[u8]) -> PyResult<PyArrowType<Schema>> {
        (self.0)(data)
            .map(|s| PyArrowType(s.as_ref().clone()))
            .map_err(to_python_error)
    }
}
struct PythonProvider(Py<PyAny>);
impl SchemaProvider for PythonProvider {
    fn fetch(&self, reference: &SchemaReference) -> Result<SchemaDocument> {
        if reference.filesystem.is_some() {
            return Err(fsspec_rs::FsError::NotSupported(
                "Python schema providers accept URL storage options, not Rust filesystem instances"
                    .into(),
            )
            .into());
        }
        crate::attach_callback(|py| {
            let module = py.import("fsspec_data.schema")?;
            let kwargs = PyDict::new(py);
            kwargs.set_item(
                "format",
                reference.format.as_ref().map(SchemaFormat::as_str),
            )?;
            kwargs.set_item("storage_options", &reference.options)?;
            let reference = module
                .getattr("SchemaRef")?
                .call((&reference.url,), Some(&kwargs))?;
            let document = self.0.bind(py).call1((reference,))?;
            let provenance = py
                .import("dataclasses")?
                .call_method1("asdict", (document.getattr("provenance")?,))?;
            let provenance = serde_json::from_str(&value_json(&provenance)?)
                .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
            Ok(SchemaDocument {
                data: document.getattr("data")?.extract()?,
                format: SchemaFormat::parse(
                    document
                        .getattr("format")?
                        .getattr("value")?
                        .extract::<&str>()?,
                )
                .map_err(to_python_error)?,
                provenance,
            })
        })
        .map_err(error)
    }
}
#[pyclass]
struct NativeSchemaProvider(Arc<dyn SchemaProvider>);
#[pymethods]
impl NativeSchemaProvider {
    fn __call__(&self, py: Python<'_>, reference: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if let Some(provider) =
            (self.0.as_ref() as &dyn std::any::Any).downcast_ref::<PythonProvider>()
        {
            return provider.0.bind(py).call1((reference,)).map(Bound::unbind);
        }
        let format = reference.getattr("format")?;
        let reference = SchemaReference {
            url: reference.getattr("url")?.extract()?,
            format: if format.is_none() {
                None
            } else {
                Some(
                    SchemaFormat::parse(format.getattr("value")?.extract::<&str>()?)
                        .map_err(to_python_error)?,
                )
            },
            options: string_options(Some(&reference.getattr("storage_options")?))?,
            filesystem: None,
        };
        let document = self.0.fetch(&reference).map_err(to_python_error)?;
        let module = py.import("fsspec_data.schema")?;
        let provenance = module.getattr("SchemaProvenance")?.call1((
            document.provenance.source,
            document.provenance.format,
            document.provenance.provider,
            document.provenance.identifier,
            document.provenance.version,
        ))?;
        let format = module
            .getattr("SchemaFormat")?
            .call1((document.format.as_str(),))?;
        module
            .getattr("SchemaDocument")?
            .call1((PyBytes::new(py, &document.data), format, provenance))
            .map(Bound::unbind)
    }
}
struct PythonConverter {
    source: String,
    target: String,
    implementation: Py<PyAny>,
}
impl Converter for PythonConverter {
    fn source_type(&self) -> &str {
        &self.source
    }
    fn target_type(&self) -> &str {
        &self.target
    }
    fn convert(
        &self,
        source: &ConversionEndpoint,
        target: &ConversionEndpoint,
        options: &HashMap<String, String>,
    ) -> Result<()> {
        if source.filesystem.is_some() || target.filesystem.is_some() {
            return Err(fsspec_rs::FsError::NotSupported(
                "Python converters accept URL storage options, not Rust filesystem instances"
                    .into(),
            )
            .into());
        }
        crate::attach_callback(|py| {
            let kwargs = PyDict::new(py);
            kwargs.set_item("source_options", &source.options)?;
            kwargs.set_item("target_options", &target.options)?;
            kwargs.set_item("conversion_options", options)?;
            self.implementation
                .bind(py)
                .call_method("convert", (&source.url, &target.url), Some(&kwargs))
                .map(|_| ())
        })
        .map_err(error)
    }
}
#[pyclass]
pub(super) struct NativeConverterRegistry(Option<ConverterRegistry>);
impl NativeConverterRegistry {
    fn registry(&self) -> &ConverterRegistry {
        self.0.as_ref().unwrap_or(&DEFAULT_CONVERTERS)
    }
}
#[pymethods]
impl NativeConverterRegistry {
    #[new]
    fn new(shared: bool) -> Self {
        Self((!shared).then(ConverterRegistry::new))
    }
    fn register(&self, converter: &Bound<'_, PyAny>, replace: bool, builtin: bool) -> PyResult<()> {
        let converter = Arc::new(PythonConverter {
            source: converter.getattr("source_type")?.extract()?,
            target: converter.getattr("target_type")?.extract()?,
            implementation: converter.clone().unbind(),
        });
        if builtin {
            self.registry().register_builtin(converter)
        } else {
            self.registry().register_shared(converter, replace)
        }
        .map_err(to_python_error)
    }
    fn registered(&self, source: &str, target: &str) -> PyResult<bool> {
        self.registry()
            .registered(source, target)
            .map(|v| v.is_some())
            .map_err(to_python_error)
    }
    fn get(&self, source: &str, target: &str) -> PyResult<NativeConverter> {
        self.registry()
            .get(source, target)
            .map(NativeConverter)
            .map_err(to_python_error)
    }
    fn routes(&self) -> PyResult<Vec<(String, String)>> {
        self.registry().try_routes().map_err(to_python_error)
    }
}
#[pyclass]
struct NativeConverter(Arc<dyn Converter>);
#[pymethods]
impl NativeConverter {
    #[pyo3(signature = (source, target=None, *, source_options=None, target_options=None, conversion_options=None))]
    fn convert(
        &self,
        py: Python<'_>,
        source: &Bound<'_, PyAny>,
        target: Option<&Bound<'_, PyAny>>,
        source_options: Option<&Bound<'_, PyAny>>,
        target_options: Option<&Bound<'_, PyAny>>,
        conversion_options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        if let Some(converter) =
            (self.0.as_ref() as &dyn std::any::Any).downcast_ref::<PythonConverter>()
        {
            let kwargs = PyDict::new(py);
            kwargs.set_item("source_options", source_options)?;
            kwargs.set_item("target_options", target_options)?;
            kwargs.set_item("conversion_options", conversion_options)?;
            return converter
                .implementation
                .bind(py)
                .call_method("convert", (source, target), Some(&kwargs))
                .map(Bound::unbind);
        }
        let source = ConversionEndpoint {
            url: source.extract()?,
            options: string_options(source_options)?,
            filesystem: None,
        };
        let target = ConversionEndpoint {
            url: target
                .ok_or_else(|| {
                    pyo3::exceptions::PyTypeError::new_err("native converters require a target URL")
                })?
                .extract()?,
            options: string_options(target_options)?,
            filesystem: None,
        };
        self.0
            .convert(&source, &target, &string_options(conversion_options)?)
            .map_err(to_python_error)?;
        Ok(py.None())
    }
}
pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<NativeSchemaRegistry>()?;
    m.add_class::<NativeConverterRegistry>()?;
    DEFAULT_SCHEMA_RESOLVERS.set_discovery(Arc::new(|kind, name| {
        crate::attach_callback(|py| {
            py.import("fsspec_data.schema")?
                .getattr("DEFAULT_SCHEMA_RESOLVERS")?
                .call_method1("_discover", (kind, name))
                .map(|_| ())
        })
        .map_err(error)
    }));
    DEFAULT_CONVERTERS.set_discovery(Arc::new(|_, _| {
        crate::attach_callback(|py| {
            py.import("fsspec_data.converters")?
                .getattr("DEFAULT_CONVERTERS")?
                .call_method0("load_entry_points")
                .map(|_| ())
        })
        .map_err(error)
    }));
    Ok(())
}
