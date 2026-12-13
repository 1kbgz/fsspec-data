//! Schema and resource-converter handles share the data registry's ownership rules.
use super::{
    dispatch::{self, Object},
    operation::*,
    *,
};
use crate::*;
use std::{
    collections::HashMap,
    io::{Cursor, Read},
    sync::Mutex,
};

pub(super) fn foreign_decoder(handle: Handle) -> Result<SchemaDecoder> {
    handle.validate()?;
    Ok(Arc::new(move |bytes| {
        let input = dispatch::export(Object::Raw(Mutex::new(Box::new(Cursor::new(
            bytes.to_vec(),
        )))));
        let response = handle.call(DECODE_SCHEMA, json!({}), Some(&input), None, None)?;
        dispatch::input_schema(Some(response.schema))
    }))
}
pub(super) struct ForeignProvider(pub Handle);
impl SchemaProvider for ForeignProvider {
    fn fetch(&self, reference: &SchemaReference) -> Result<SchemaDocument> {
        if reference.filesystem.is_some() {
            return Err(fsspec_rs::FsError::NotSupported("schema provider C ABI requires a URL and storage options; an explicit filesystem cannot cross this interface".into()).into());
        }
        let response = self.0.call(FETCH_SCHEMA, json!({"url":reference.url,"format":reference.format.as_ref().map(SchemaFormat::as_str),"options":reference.options}), None, None, None)?;
        let metadata = response.json()?;
        let mut reader = adapters::ForeignRaw(response.handle);
        let mut data = Vec::new();
        reader.read_to_end(&mut data)?;
        Ok(SchemaDocument {
            data,
            format: SchemaFormat::parse(text(&metadata, "format")?)?,
            provenance: serde_json::from_value(metadata["provenance"].clone())?,
        })
    }
}
pub(super) struct ForeignConverter {
    pub handle: Handle,
    pub source_type: String,
    pub target_type: String,
}
fn endpoint_json(endpoint: &ConversionEndpoint) -> Result<Value> {
    if endpoint.filesystem.is_some() {
        return Err(fsspec_rs::FsError::NotSupported("converter C ABI requires URLs and storage options; an explicit filesystem cannot cross this interface".into()).into());
    }
    Ok(json!({"url":endpoint.url,"options":endpoint.options}))
}
fn endpoint(value: &Value) -> Result<ConversionEndpoint> {
    Ok(ConversionEndpoint {
        url: text(value, "url")?.into(),
        options: serde_json::from_value(value["options"].clone())?,
        filesystem: None,
    })
}
impl Converter for ForeignConverter {
    fn source_type(&self) -> &str {
        &self.source_type
    }
    fn target_type(&self) -> &str {
        &self.target_type
    }
    fn convert(
        &self,
        source: &ConversionEndpoint,
        target: &ConversionEndpoint,
        options: &HashMap<String, String>,
    ) -> Result<()> {
        self.handle.json(CONVERT, json!({"source":endpoint_json(source)?, "target":endpoint_json(target)?, "options":options})).map(|_| ())
    }
}
fn text<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .ok_or_else(|| invalid(format!("missing or invalid {key}")))
}
fn child_handle(child: Option<&Handle>) -> Result<Handle> {
    unsafe {
        child
            .ok_or_else(|| invalid("missing implementation handle"))?
            .retain_foreign()
    }
}
pub(super) fn registry(op: u32, args: Value, child: Option<&Handle>) -> Result<Response> {
    let replace = || {
        args["replace"]
            .as_bool()
            .ok_or_else(|| invalid("missing replace flag"))
    };
    match op {
        REGISTER_SCHEMA_FORMAT => {
            DEFAULT_SCHEMA_RESOLVERS.register_format(
                SchemaFormat::parse(text(&args, "name")?)?,
                foreign_decoder(child_handle(child)?)?,
                replace()?,
            )?;
            Response::value(Value::Null)
        }
        GET_SCHEMA_FORMAT => dispatch::object_response(
            Object::SchemaDecoder(
                DEFAULT_SCHEMA_RESOLVERS.decoder(&SchemaFormat::parse(text(&args, "name")?)?)?,
            ),
            Value::Null,
        ),
        SCHEMA_FORMATS => Response::value(json!(DEFAULT_SCHEMA_RESOLVERS.formats()?)),
        REGISTER_SCHEMA_PROVIDER => {
            let name = text(&args, "name")?;
            let provider = Arc::new(ForeignProvider(child_handle(child)?));
            if args["builtin"] == true {
                DEFAULT_SCHEMA_RESOLVERS.register_builtin_local(
                    crate::source_registry::normalize_protocol(name)?,
                    provider,
                );
            } else {
                DEFAULT_SCHEMA_RESOLVERS.register_provider_shared(name, provider, replace()?)?;
            }
            Response::value(Value::Null)
        }
        GET_SCHEMA_PROVIDER => {
            match DEFAULT_SCHEMA_RESOLVERS.provider_local(text(&args, "name")?)? {
                Some(provider) => {
                    if let Some(f) =
                        (provider.as_ref() as &dyn std::any::Any).downcast_ref::<ForeignProvider>()
                    {
                        return dispatch::retained(&f.0, json!(true));
                    }
                    dispatch::object_response(Object::SchemaProvider(provider), json!(true))
                }
                None => Response::value(json!(false)),
            }
        }
        SCHEMA_PROVIDERS => Response::value(json!(DEFAULT_SCHEMA_RESOLVERS.providers()?)),
        REGISTER_CONVERTER => {
            let converter = ForeignConverter {
                handle: child_handle(child)?,
                source_type: text(&args, "source")?.into(),
                target_type: text(&args, "target")?.into(),
            };
            if args["builtin"] == true {
                DEFAULT_CONVERTERS.register_builtin_local(
                    (
                        crate::converter::normalize_type(&converter.source_type)?,
                        crate::converter::normalize_type(&converter.target_type)?,
                    ),
                    Arc::new(converter),
                );
            } else {
                DEFAULT_CONVERTERS.register(converter, replace()?)?;
            }
            Response::value(Value::Null)
        }
        GET_CONVERTER => {
            let converter = DEFAULT_CONVERTERS.get_local(
                crate::converter::normalize_type(text(&args, "source")?)?,
                crate::converter::normalize_type(text(&args, "target")?)?,
            )?;
            if let Some(f) =
                (converter.as_ref() as &dyn std::any::Any).downcast_ref::<ForeignConverter>()
            {
                return dispatch::retained(&f.handle, Value::Null);
            }
            dispatch::object_response(Object::Converter(converter), Value::Null)
        }
        CONVERTERS => Response::value(json!(DEFAULT_CONVERTERS.try_routes()?)),
        _ => Err(invalid("unsupported extension registry operation")),
    }
}
pub(super) fn dispatch(
    object: &Object,
    op: u32,
    args: Value,
    child: Option<&Handle>,
) -> Result<Response> {
    match object {
        Object::SchemaDecoder(decoder) if op == DECODE_SCHEMA => {
            let mut input = adapters::ForeignRaw(child_handle(child)?);
            let mut bytes = Vec::new();
            input.read_to_end(&mut bytes)?;
            let schema = decoder(&bytes)?;
            Ok(Response {
                schema: FFI_ArrowSchema::try_from(schema.as_ref())?,
                ..Response::default()
            })
        }
        Object::SchemaProvider(provider) if op == FETCH_SCHEMA => {
            let reference = SchemaReference {
                url: text(&args, "url")?.into(),
                format: args["format"]
                    .as_str()
                    .map(SchemaFormat::parse)
                    .transpose()?,
                options: serde_json::from_value(args["options"].clone())?,
                filesystem: None,
            };
            let document = provider.fetch(&reference)?;
            dispatch::object_response(
                Object::Raw(Mutex::new(Box::new(Cursor::new(document.data)))),
                json!({"format":document.format.as_str(),"provenance":document.provenance}),
            )
        }
        Object::Converter(converter) if op == CONVERT => {
            converter.convert(
                &endpoint(&args["source"])?,
                &endpoint(&args["target"])?,
                &serde_json::from_value(args["options"].clone())?,
            )?;
            Response::value(Value::Null)
        }
        _ => Err(invalid("unsupported extension operation")),
    }
}
