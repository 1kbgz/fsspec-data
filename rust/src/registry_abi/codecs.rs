use super::{
    dispatch::{self, Object},
    operation::*,
    *,
};
use crate::*;
use arrow::{
    array::{Array, RecordBatch, RecordBatchReader, StructArray},
    datatypes::SchemaRef,
    ffi::{from_ffi, to_ffi},
    ffi_stream::RecordBatchStreamReader,
};
use std::{
    io::{self, Cursor, Read, Write},
    sync::Mutex,
};

pub(super) struct ForeignCodec {
    handle: Handle,
    descriptor: CodecDescriptor,
    builtin: bool,
    options: CodecOptions,
    encoding: Encoding,
}
impl ForeignCodec {
    pub(super) fn new(handle: Handle) -> Result<Self> {
        let info = handle.json(CODEC_INFO, json!({}))?;
        let builtin = info
            .get("builtin")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let options = serde_json::from_value(info.get("options").cloned().unwrap_or(json!({})))?;
        let encoding: Encoding = serde_json::from_value(
            info.get("encoding")
                .cloned()
                .unwrap_or_else(|| json!({"format":info["name"],"options":{}})),
        )?;
        let mut descriptor: CodecDescriptor = serde_json::from_value(info)?;
        descriptor.validate()?;
        Ok(Self {
            handle,
            descriptor,
            builtin,
            options,
            encoding,
        })
    }
}
impl Codec for ForeignCodec {
    fn encoding(&self) -> Encoding {
        self.encoding.clone()
    }
    fn options(&self) -> CodecOptions {
        self.options.clone()
    }
    fn configure(&self, options: &CodecOptions) -> Result<Arc<dyn Codec>> {
        let response = self.handle.call(
            CONFIGURE_CODEC,
            serde_json::to_value(options)?,
            None,
            None,
            None,
        )?;
        Ok(Arc::new(Self::new(response.handle)?))
    }
    fn is_builtin(&self) -> bool {
        self.builtin
    }
    fn format(&self) -> DataFormat {
        DataFormat::new(&self.descriptor.name).expect("validated codec name")
    }
    fn descriptor(&self) -> CodecDescriptor {
        self.descriptor.clone()
    }
    fn capabilities(&self) -> CodecCapabilities {
        self.descriptor.capabilities
    }
    fn encode_stream(
        &self,
        schema: SchemaRef,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
        output: &mut (dyn Write + Send),
    ) -> Result<()> {
        crate::codec::encode_via_owned_writer(self, schema, batches, output)
    }
    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        let output = dispatch::export(Object::Output(Mutex::new(output)));
        let response = self.handle.call(
            START_CODEC_WRITER,
            json!({}),
            Some(&output),
            Some(FFI_ArrowSchema::try_from(schema.as_ref())?),
            None,
        )?;
        response.handle.validate()?;
        Ok(Box::new(ForeignWriter(response.handle)))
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
        if cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        let reader = dispatch::export(Object::Raw(Mutex::new(reader)));
        let response = self.handle.call(DECODE, json!({"batch_size":options.batch_size,"row_limit":options.row_limit,"byte_limit":options.byte_limit}), Some(&reader), schema.as_ref().map(|s| FFI_ArrowSchema::try_from(s.as_ref())).transpose()?, None)?;
        let reader = RecordBatchStreamReader::try_new(response.stream)?;
        DecodedStream::new(
            reader.schema(),
            Box::new(reader.map(|b| b.map_err(Into::into))),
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
        let reader = dispatch::export(Object::Raw(Mutex::new(Box::new(Cursor::new(
            sample.to_vec(),
        )))));
        let response = self.handle.call(
            INFER_SCHEMA,
            json!({"max_records":max_records,"truncated":truncated}),
            Some(&reader),
            None,
            None,
        )?;
        dispatch::input_schema(Some(response.schema))
    }
}
struct ForeignWriter(Handle);
impl CodecWriter for ForeignWriter {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        let (array, _) = to_ffi(&StructArray::from(batch.clone()).to_data())?;
        self.0.call(
            WRITE_BATCH,
            json!({}),
            None,
            Some(FFI_ArrowSchema::try_from(batch.schema().as_ref())?),
            Some(array),
        )?;
        Ok(())
    }
    fn finish(self: Box<Self>) -> Result<()> {
        self.0.json(FINISH, json!({})).map(|_| ())
    }
}
struct ForeignOutput(Handle);
impl Write for ForeignOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let bytes = &bytes[..bytes.len().min(64 * 1024)];
        let value = self
            .0
            .json(WRITE, json!({"bytes": bytes}))
            .map_err(io::Error::other)?;
        let written: usize = serde_json::from_value(value).map_err(io::Error::other)?;
        if written > bytes.len() {
            return Err(io::Error::other("output returned an invalid byte count"));
        }
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0
            .json(FLUSH, json!({}))
            .map(|_| ())
            .map_err(io::Error::other)
    }
}
pub(super) fn dispatch(
    object: &Object,
    op: u32,
    args: Value,
    child: Option<&Handle>,
    schema: Option<FFI_ArrowSchema>,
    array: Option<FFI_ArrowArray>,
) -> Result<Response> {
    match object {
        Object::Codec(codec) => match op {
            CONFIGURE_CODEC => {
                let codec = codec.configure(&serde_json::from_value(args)?)?;
                Ok(Response {
                    handle: dispatch::export(Object::Codec(codec)),
                    ..Response::default()
                })
            }
            CODEC_INFO => {
                let mut info = serde_json::to_value(codec.descriptor())?;
                info["builtin"] = json!(codec.is_builtin());
                info["options"] = serde_json::to_value(codec.options())?;
                info["encoding"] = serde_json::to_value(codec.encoding())?;
                Response::value(info)
            }
            DECODE | INFER_SCHEMA => {
                let reader = child.ok_or_else(|| invalid("missing codec reader"))?;
                let mut reader = super::adapters::ForeignRaw(unsafe { reader.retain_foreign()? });
                if op == INFER_SCHEMA {
                    let mut sample = Vec::new();
                    reader.read_to_end(&mut sample)?;
                    let schema = codec.infer_schema(
                        &sample,
                        serde_json::from_value(args["max_records"].clone())?,
                        serde_json::from_value(args["truncated"].clone())?,
                    )?;
                    return Ok(Response {
                        schema: FFI_ArrowSchema::try_from(schema.as_ref())?,
                        ..Response::default()
                    });
                }
                let options = StreamOptions {
                    batch_size: serde_json::from_value(args["batch_size"].clone())?,
                    row_limit: serde_json::from_value(args["row_limit"].clone())?,
                    byte_limit: serde_json::from_value(args["byte_limit"].clone())?,
                };
                let stream = codec.decode_reader(
                    Box::new(reader),
                    schema
                        .map(|s| dispatch::input_schema(Some(s)))
                        .transpose()?,
                    options,
                    CancellationToken::new(),
                )?;
                Ok(Response {
                    stream: FFI_ArrowArrayStream::new(Box::new(dispatch::Batches(stream))),
                    ..Response::default()
                })
            }
            START_CODEC_WRITER => {
                let output = child.ok_or_else(|| invalid("missing codec output"))?;
                let output = ForeignOutput(unsafe { output.retain_foreign()? });
                let writer =
                    codec.start_owned_writer(dispatch::input_schema(schema)?, Box::new(output))?;
                dispatch::object_response(
                    Object::CodecWriter(Mutex::new(Some(writer))),
                    Value::Null,
                )
            }
            _ => Err(invalid("unsupported codec operation")),
        },
        Object::CodecWriter(writer) => {
            let mut writer = writer.lock().unwrap_or_else(|e| e.into_inner());
            match op {
                WRITE_BATCH => {
                    let writer = writer
                        .as_mut()
                        .ok_or_else(|| invalid("codec writer is finished"))?;
                    let schema = schema.ok_or_else(|| invalid("missing batch schema"))?;
                    let array = array.ok_or_else(|| invalid("missing batch array"))?;
                    if array.is_released() || schema.release().is_none() {
                        return Err(invalid("released batch"));
                    }
                    let data = unsafe { from_ffi(array, &schema)? };
                    if !matches!(data.data_type(), arrow::datatypes::DataType::Struct(_)) {
                        return Err(invalid("batch must be a struct array"));
                    }
                    let array = StructArray::from(data);
                    if array.null_count() != 0 {
                        return Err(invalid("batch cannot have null struct rows"));
                    }
                    let batch = RecordBatch::from(array);
                    let batch = RecordBatch::try_new_with_options(
                        dispatch::input_schema(Some(schema))?,
                        batch.columns().to_vec(),
                        &arrow::array::RecordBatchOptions::new()
                            .with_row_count(Some(batch.num_rows())),
                    )?;
                    writer.write_batch(&batch)?;
                }
                FINISH => {
                    if let Some(writer) = writer.take() {
                        writer.finish()?;
                    }
                }
                _ => return Err(invalid("unsupported codec writer operation")),
            }
            Response::value(Value::Null)
        }
        Object::Output(output) => {
            let mut output = output.lock().unwrap_or_else(|e| e.into_inner());
            match op {
                WRITE => {
                    let bytes: Vec<u8> = serde_json::from_value(args["bytes"].clone())?;
                    if bytes.len() > 64 * 1024 {
                        return Err(invalid("codec output transfer exceeds 64 KiB"));
                    }
                    Response::value(json!(output.write(&bytes)?))
                }
                FLUSH => {
                    output.flush()?;
                    Response::value(Value::Null)
                }
                _ => Err(invalid("unsupported output operation")),
            }
        }
        _ => Err(invalid("unsupported codec handle")),
    }
}
