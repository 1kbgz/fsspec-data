use super::{operation::*, *};
use crate::{
    sink::{DataSink, DataWriter, RecoveryAction, WriteMode},
    *,
};
use arrow::{
    array::{Array, RecordBatch, RecordBatchReader, StructArray},
    datatypes::Schema,
    error::ArrowError,
    ffi::from_ffi,
};
use serde_json::{json, Value};
use std::{
    io::SeekFrom,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Mutex},
};

pub(super) enum Object {
    Registry,
    Discovery(Arc<super::Discovery>),
    Watch(Box<super::watches::Reader>),
    AsyncOperation(super::asynchronous::Pending),
    AsyncWatch(Arc<super::async_watches::Reader>),
    AsyncStream(Arc<super::asynchronous::Reader>),
    AsyncNotify(Mutex<Option<futures::channel::oneshot::Sender<()>>>),
    ViewRenderer(Arc<dyn ViewRenderer>),
    SchemaDecoder(SchemaDecoder),
    SchemaProvider(Arc<dyn SchemaProvider>),
    Converter(Arc<dyn Converter>),
    Codec(Arc<dyn Codec>),
    CodecWriter(Mutex<Option<Box<dyn CodecWriter>>>),
    Output(Mutex<Box<dyn std::io::Write + Send>>),
    SourceFactory(Arc<dyn DataSourceFactory>),
    SinkFactory(Arc<dyn DataSinkFactory>),
    Source(Arc<dyn DataSource>),
    Sink(RegisteredSink),
    Writer(Mutex<RegisteredWriter>),
    Raw(Mutex<Box<dyn CodecReader>>),
}

pub(super) fn export(object: Object) -> Handle {
    export_arc(Arc::new(object))
}
fn export_arc(object: Arc<Object>) -> Handle {
    unsafe extern "C" fn retain(data: *mut c_void) -> *mut c_void {
        Box::into_raw(Box::new((&*data.cast::<Arc<Object>>()).clone())).cast()
    }
    unsafe extern "C" fn release(data: *mut c_void) {
        drop(Box::from_raw(data.cast::<Arc<Object>>()));
    }
    Handle {
        data: Box::into_raw(Box::new(object)).cast(),
        invoke: Some(invoke),
        retain: Some(retain),
        release: Some(release),
        ..Handle::default()
    }
}
// A handle returned by the host may have originated here. Only this module's
// invoke callback accepts this module's Arc<Object> as its context.
pub(super) fn local(handle: &Handle) -> Option<&Object> {
    if handle.data.is_null() || !std::ptr::fn_addr_eq(handle.invoke?, invoke as Invoke) {
        return None;
    }
    // SAFETY: the handle contract requires data valid for invoke for the
    // lifetime of the handle. This is the same borrow made by invoke below.
    Some(unsafe { &*handle.data.cast::<Arc<Object>>() })
}

pub(super) fn retained(handle: &Handle, value: Value) -> Result<Response> {
    Ok(Response {
        handle: unsafe { handle.retain_foreign()? },
        ..Response::value(value)?
    })
}

unsafe extern "C" fn invoke(
    data: *mut c_void,
    op: u32,
    args: *const u8,
    len: usize,
    child: *const Handle,
    schema: *mut FFI_ArrowSchema,
    array: *mut FFI_ArrowArray,
    out: *mut Response,
) {
    // The caller provides valid pointers and uninitialized output storage. Consume
    // Arrow inputs before parsing so errors release transferred buffers too.
    let schema = (!schema.is_null()).then(|| FFI_ArrowSchema::from_raw(schema));
    let array = (!array.is_null()).then(|| FFI_ArrowArray::from_raw(array));
    let result = catch_unwind(AssertUnwindSafe(|| {
        let args = if len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(args, len)
        };
        let args: Value = serde_json::from_slice(args)?;
        run(
            &*data.cast::<Arc<Object>>(),
            op,
            args,
            child.as_ref(),
            schema,
            array,
        )
    }));
    let response = match result {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => Response::error(error),
        Err(_) => Response::error(
            OperationError::Detailed {
                kind: ErrorKind::Other,
                message: "data provider panicked".into(),
                retry_safe: false,
            }
            .into(),
        ),
    };
    out.write(response);
}
fn text<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("missing or invalid {key}")))
}
fn uint(args: &Value, key: &str) -> Result<u64> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid(format!("missing or invalid {key}")))
}
pub(super) fn input_schema(schema: Option<FFI_ArrowSchema>) -> Result<Arc<Schema>> {
    let schema = schema.ok_or_else(|| invalid("missing Arrow schema"))?;
    if schema.release().is_none() {
        return Err(invalid("released Arrow schema"));
    }
    Ok(Arc::new(Schema::try_from(&schema)?))
}

pub(super) fn object_response(object: Object, value: Value) -> Result<Response> {
    Ok(Response {
        handle: export(object),
        ..Response::value(value)?
    })
}
fn run(
    object: &Object,
    op: u32,
    args: Value,
    child: Option<&Handle>,
    schema: Option<FFI_ArrowSchema>,
    array: Option<FFI_ArrowArray>,
) -> Result<Response> {
    match object {
        Object::ViewRenderer(_) => super::renderers::render(object, op, args),
        Object::SchemaDecoder(_) | Object::SchemaProvider(_) | Object::Converter(_) => {
            super::extensions::dispatch(object, op, args, child)
        }
        Object::Codec(_) | Object::CodecWriter(_) | Object::Output(_) => {
            super::codecs::dispatch(object, op, args, child, schema, array)
        }
        Object::Discovery(loader) if op == DISCOVER => {
            let [kind, name, key]: [String; 3] = serde_json::from_value(args)?;
            loader(&kind, &name, &key)?;
            Response::value(Value::Null)
        }
        Object::Registry => match op {
            SET_DISCOVERY => {
                let loader = child.ok_or_else(|| invalid("missing discovery callback"))?;
                let loader = unsafe { loader.retain_foreign()? };
                discovery::install(Arc::new(move |kind, name, key| {
                    loader.json(DISCOVER, json!([kind, name, key])).map(|_| ())
                }));
                Response::value(Value::Null)
            }
            IS_REGISTERED => {
                let [kind, name, key]: [String; 3] = serde_json::from_value(args)?;
                Response::value(json!(discovery::registered_local(&kind, &name, &key)?))
            }
            REGISTER_VIEW_RENDERER..=VIEW_RENDERERS => super::renderers::registry(op, args, child),
            REGISTER_SCHEMA_FORMAT..=CONVERTERS => super::extensions::registry(op, args, child),
            REGISTER_CODEC => {
                let child = child.ok_or_else(|| invalid("missing codec handle"))?;
                let codec = super::codecs::ForeignCodec::new(unsafe { child.retain_foreign()? })?;
                let replace = args["replace"]
                    .as_bool()
                    .ok_or_else(|| invalid("missing replace flag"))?;
                DEFAULT_REGISTRY.register(codec, replace)?;
                Response::value(Value::Null)
            }
            GET_CODEC => object_response(
                Object::Codec(DEFAULT_REGISTRY.get_local(text(&args, "name")?)?),
                Value::Null,
            ),
            CODECS => Response::value(serde_json::to_value(DEFAULT_REGISTRY.descriptors()?)?),
            CODEC_FROM_PATH => Response::value(json!(DEFAULT_REGISTRY
                .from_path(text(&args, "path")?)?
                .map(|f| f.as_str().to_owned()))),
            GET_FACTORY => {
                let [kind, protocol]: [String; 2] = serde_json::from_value(args)?;
                match kind.as_str() {
                    "source" => {
                        if let Some(factory) = DEFAULT_SOURCES.factory(&protocol)? {
                            if let Some(f) = (factory.as_ref() as &dyn std::any::Any)
                                .downcast_ref::<adapters::ForeignSourceFactory>()
                            {
                                return retained(&f.0, Value::Null);
                            }
                            return object_response(Object::SourceFactory(factory), Value::Null);
                        }
                    }
                    "sink" => {
                        if let Some(factory) = DEFAULT_SINKS.factory(&protocol)? {
                            if let Some(f) = (factory.as_ref() as &dyn std::any::Any)
                                .downcast_ref::<adapters::ForeignSinkFactory>()
                            {
                                return retained(&f.0, Value::Null);
                            }
                            return object_response(Object::SinkFactory(factory), Value::Null);
                        }
                    }
                    _ => return Err(invalid("unknown factory kind")),
                }
                Response::value(Value::Null)
            }
            REGISTER_SOURCE | REGISTER_SINK => {
                let protocol = text(&args, "protocol")?;
                let replace = args
                    .get("replace")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| invalid("missing replace flag"))?;
                let child = child.ok_or_else(|| invalid("missing factory handle"))?;
                let child = unsafe { child.retain_foreign()? };
                let schema = discovery::advertised_schema(&args)?;
                if op == REGISTER_SOURCE {
                    DEFAULT_SOURCES.register(
                        protocol,
                        adapters::ForeignSourceFactory(child, schema),
                        replace,
                    )?;
                } else {
                    DEFAULT_SINKS.register(
                        protocol,
                        adapters::ForeignSinkFactory(child, schema),
                        replace,
                    )?;
                }
                Response::value(Value::Null)
            }
            OPEN_SOURCE | OPEN_SINK => {
                let url = text(&args, "url")?;
                let options = serde_json::from_value(args["options"].clone())?;
                if op == OPEN_SOURCE {
                    // Forward the provider's response intact, including its optional
                    // capabilities. Wrapping it would advertise newer operations to legacy providers.
                    let factory = DEFAULT_SOURCES.resolve_factory(url)?;
                    if let Some(f) = factory.as_deref().and_then(|f| {
                        (f as &dyn std::any::Any).downcast_ref::<adapters::ForeignSourceFactory>()
                    }) {
                        return f.0.call(CREATE, args, None, None, None);
                    }
                    let (source, path) =
                        crate::source_registry::open_resolved(factory, url, &options)?;
                    super::scans::source_response(source, path)
                } else {
                    object_response(
                        Object::Sink(DEFAULT_SINKS.open(url, &options)?),
                        Value::Null,
                    )
                }
            }
            SOURCES if args["capabilities"].as_bool() == Some(true) => {
                Response::value(json!({"storage_options_schema": 1}))
            }
            SOURCES => Response::value(json!(DEFAULT_SOURCES.protocols())),
            SINKS => Response::value(json!(DEFAULT_SINKS.protocols())),
            STORAGE_OPTIONS_SCHEMA => {
                let [kind, protocol]: [String; 2] = serde_json::from_value(args)?;
                Response::value(json!(discovery::storage_options_schema_local(
                    &kind, &protocol
                )?))
            }
            _ => Err(invalid("unsupported registry operation")),
        },
        Object::SourceFactory(factory) if op == CREATE => {
            let (source, path) = factory.open(
                text(&args, "url")?,
                &serde_json::from_value(args["options"].clone())?,
            )?;
            super::scans::source_response(source, path)
        }
        Object::SinkFactory(factory) if op == CREATE => object_response(
            Object::Sink(factory.open(
                text(&args, "url")?,
                &serde_json::from_value(args["options"].clone())?,
            )?),
            Value::Null,
        ),
        Object::AsyncOperation(pending) => super::asynchronous::operation(pending, op, child),
        Object::AsyncWatch(reader) => super::async_watches::read(reader.clone(), op),
        Object::AsyncStream(reader) => super::asynchronous::read(reader.clone(), op),
        Object::AsyncNotify(sender) if op == ASYNC_READY => {
            if let Some(sender) = sender.lock().unwrap().take() {
                let _ = sender.send(());
            }
            Response::value(Value::Null)
        }
        Object::Watch(reader) => super::watches::call(reader, op),
        Object::Source(source) => {
            let path = text(&args, "path")?;
            match op {
                WATCH_ASYNC => super::async_watches::open(source.clone(), args),
                WATCH => super::watches::open(source.as_ref(), path, &args),
                ARRAY_INFO => {
                    let info = source.array_info(path)?;
                    info.validate()?;
                    Response::value(serde_json::to_value(info)?)
                }
                READ_ARRAY_ASYNC => {
                    let path = path.to_owned();
                    let source = source.clone();
                    let selection = serde_json::from_value(args["selection"].clone())?;
                    let options = serde_json::from_value(args["options"].clone())?;
                    let timeout: Option<u64> = serde_json::from_value(args["timeout_ms"].clone())?;
                    let deadline = timeout
                        .map(|ms| {
                            std::time::Instant::now()
                                .checked_add(std::time::Duration::from_millis(ms))
                                .ok_or_else(|| invalid("timeout too large"))
                        })
                        .transpose()?;
                    let control = crate::ArrayReadControl {
                        cancellation: Default::default(),
                        deadline,
                    };
                    let token = control.cancellation.clone();
                    super::asynchronous::pending(
                        crate::async_source::Task::spawn(async move {
                            control.check()?;
                            let block = source
                                .read_array_async(path, selection, options, control.clone())
                                .await?;
                            control.check()?;
                            array_result(block, options)
                        })?,
                        token,
                    )
                }
                READ_ARRAY => {
                    let selection = serde_json::from_value(args["selection"].clone())?;
                    let options: crate::ArrayReadOptions =
                        serde_json::from_value(args["options"].clone())?;
                    let block = source.read_array(path, &selection, options)?;
                    array_result(block, options)
                }
                SCAN_ASYNC => super::asynchronous::open(source.clone(), args),
                DESCRIBE => Response::value(node_json(&source.describe(path)?)),
                CHILDREN => Response::value(Value::Array(
                    source.children(path)?.iter().map(node_json).collect(),
                )),
                METADATA => Response::value(Value::Object(source.metadata(path)?)),
                SCHEMA => Ok(Response {
                    schema: FFI_ArrowSchema::try_from(source.schema(path)?.as_ref())?,
                    ..Response::default()
                }),
                SCAN | SCAN_REQUEST => {
                    let options = StreamOptions {
                        batch_size: serde_json::from_value(args["batch_size"].clone())?,
                        row_limit: serde_json::from_value(args["row_limit"].clone())?,
                        byte_limit: serde_json::from_value(args["byte_limit"].clone())?,
                    };
                    let stream = if op == SCAN_REQUEST {
                        let request: ScanRequest = serde_json::from_value(args["request"].clone())?;
                        source.scan_request(path, &request, options, CancellationToken::new())?
                    } else {
                        let selection = ScanSelection {
                            columns: serde_json::from_value(args["columns"].clone())?,
                            row_offset: serde_json::from_value(args["row_offset"].clone())?,
                        };
                        source.scan_selected(path, &selection, options, CancellationToken::new())?
                    };
                    Ok(Response {
                        stream: FFI_ArrowArrayStream::new(Box::new(Batches(stream))),
                        ..Response::default()
                    })
                }
                OPEN_RAW => {
                    object_response(Object::Raw(Mutex::new(source.open_raw(path)?)), Value::Null)
                }
                _ => Err(invalid("unsupported source operation")),
            }
        }
        Object::Sink(sink) if op == OPEN_WRITER => {
            let mode = match text(&args, "mode")? {
                "create" => WriteMode::Create,
                "append" => WriteMode::Append,
                "replace" => WriteMode::Replace,
                _ => return Err(invalid("invalid write mode")),
            };
            let writer = sink.open_writer(input_schema(schema)?, mode, args["options"].clone())?;
            let state = writer_state(&writer, Value::Null)?;
            let schema = FFI_ArrowSchema::try_from(writer.schema().as_ref())?;
            Ok(Response {
                schema,
                ..object_response(Object::Writer(Mutex::new(writer)), state)?
            })
        }
        Object::Writer(writer) => {
            let mut writer = writer.lock().unwrap_or_else(|e| e.into_inner());
            let value = match op {
                WRITER_STATE => Value::Null,
                WRITE_BATCH => {
                    let schema = schema.ok_or_else(|| invalid("missing batch schema"))?;
                    let array = array.ok_or_else(|| invalid("missing batch array"))?;
                    if array.is_released() || schema.release().is_none() {
                        return Err(invalid("released Arrow batch"));
                    }
                    let data = unsafe { from_ffi(array, &schema)? };
                    if !matches!(data.data_type(), arrow::datatypes::DataType::Struct(_)) {
                        return Err(invalid("batch must be an Arrow struct array"));
                    }
                    let array = StructArray::from(data);
                    if array.null_count() != 0 {
                        return Err(invalid("record batch cannot contain null struct rows"));
                    }
                    let batch = RecordBatch::from(array);
                    // Restore top-level schema metadata, absent from StructArray.
                    let batch = RecordBatch::try_new_with_options(
                        input_schema(Some(schema))?,
                        batch.columns().to_vec(),
                        &arrow::array::RecordBatchOptions::new()
                            .with_row_count(Some(batch.num_rows())),
                    )?;
                    writer.write_batch(
                        uint(&args, "expected_position")?,
                        text(&args, "key")?,
                        &batch,
                    )?
                }
                FLUSH => {
                    writer.flush()?;
                    Value::Null
                }
                COMMIT => writer.commit()?,
                FINISH => writer.finish()?,
                ABORT => {
                    writer.abort()?;
                    Value::Null
                }
                CLOSE => {
                    writer.close()?;
                    Value::Null
                }
                RESOLVE => writer.resolve(match args.get("retry").and_then(Value::as_bool) {
                    Some(true) => RecoveryAction::Retry,
                    Some(false) => RecoveryAction::Observe,
                    None => return Err(invalid("missing retry flag")),
                })?,
                _ => return Err(invalid("unsupported writer operation")),
            };
            Response::value(writer_state(&writer, value)?)
        }
        Object::Raw(reader) => {
            let mut reader = reader.lock().unwrap_or_else(|e| e.into_inner());
            match op {
                READ => {
                    let count = usize::try_from(uint(&args, "size")?)
                        .map_err(|_| invalid("read size exceeds address space"))?;
                    // A fixed transfer cap bounds ABI staging independently of caller buffers.
                    let mut buffer = vec![0; count.min(1024 * 1024)];
                    let read = reader.read(&mut buffer)?;
                    buffer.truncate(read);
                    Ok(Response {
                        payload: Buffer::new(buffer),
                        ..Response::default()
                    })
                }
                SEEK => {
                    let position = match text(&args, "whence")? {
                        "start" => SeekFrom::Start(uint(&args, "offset")?),
                        "current" => SeekFrom::Current(
                            args["offset"]
                                .as_i64()
                                .ok_or_else(|| invalid("invalid offset"))?,
                        ),
                        "end" => SeekFrom::End(
                            args["offset"]
                                .as_i64()
                                .ok_or_else(|| invalid("invalid offset"))?,
                        ),
                        _ => return Err(invalid("invalid seek origin")),
                    };
                    Response::value(json!(reader.seek(position)?))
                }
                _ => Err(invalid("unsupported raw file operation")),
            }
        }
        _ => Err(invalid("unsupported handle operation")),
    }
}
fn writer_state(writer: &RegisteredWriter, value: Value) -> Result<Value> {
    Ok(
        json!({"value":value,"position":writer.position(),"progress_unit":writer.progress_unit(),"recovery_token":writer.recovery_token()?}),
    )
}
pub(super) fn node_json(node: &Node) -> Value {
    json!({"path":node.path,"facets":node.facets.iter().map(|f|f.as_str()).collect::<Vec<_>>(),"writable":node.writable.iter().map(|f|f.as_str()).collect::<Vec<_>>(),"native_format":node.native_format.as_ref().map(|f|f.as_str())})
}
pub(super) struct Batches(pub DecodedStream);
impl Iterator for Batches {
    type Item = std::result::Result<RecordBatch, ArrowError>;
    fn next(&mut self) -> Option<Self::Item> {
        self.0
            .next()
            .map(|r| r.map_err(|e| ArrowError::ExternalError(Box::new(e))))
    }
}
impl RecordBatchReader for Batches {
    fn schema(&self) -> arrow::datatypes::SchemaRef {
        self.0.schema.clone()
    }
}

fn array_result(block: crate::ArrayBlock, options: crate::ArrayReadOptions) -> Result<Response> {
    options.check(&block.info)?;
    let batch = block.to_tensor()?;
    Ok(Response {
        stream: FFI_ArrowArrayStream::new(Box::new(arrow::array::RecordBatchIterator::new(
            vec![Ok(batch.clone())],
            batch.schema(),
        ))),
        ..Response::default()
    })
}
