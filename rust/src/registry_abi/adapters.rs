use super::{operation::*, *};
use crate::{
    sink::{DataSink, DataWriter, RecoveryAction, WriteMode},
    *,
};
use arrow::{
    array::{Array, RecordBatch, RecordBatchReader, StructArray},
    datatypes::{Schema, SchemaRef},
    ffi::to_ffi,
    ffi_stream::RecordBatchStreamReader,
};
use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};

pub(super) fn open_source(
    registry: &Handle,
    op: u32,
    url: &str,
    options: &FsOptions,
) -> Result<OpenedSource> {
    let response = registry.call(op, json!({"url":url,"options":options}), None, None, None)?;
    response.handle.validate()?;
    let path = response
        .json()?
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("source factory omitted path"))?
        .to_owned();
    Ok((Arc::new(ForeignSource(response.handle)), path))
}
pub(super) fn open_sink(
    registry: &Handle,
    op: u32,
    url: &str,
    options: &FsOptions,
) -> Result<RegisteredSink> {
    let response = registry.call(op, json!({"url":url,"options":options}), None, None, None)?;
    response.handle.validate()?;
    Ok(RegisteredSink::from_erased(Arc::new(ForeignSink(
        response.handle,
    ))))
}
pub(super) struct ForeignSourceFactory(pub Handle);
impl DataSourceFactory for ForeignSourceFactory {
    fn open(&self, url: &str, options: &FsOptions) -> Result<OpenedSource> {
        open_source(&self.0, CREATE, url, options)
    }
}
pub(super) struct ForeignSinkFactory(pub Handle);
impl DataSinkFactory for ForeignSinkFactory {
    fn open(&self, url: &str, options: &FsOptions) -> Result<RegisteredSink> {
        open_sink(&self.0, CREATE, url, options)
    }
}
struct ForeignSource(Handle);
impl DataSource for ForeignSource {
    fn describe(&self, path: &str) -> Result<Node> {
        parse_node(self.0.json(DESCRIBE, json!({"path":path}))?)
    }
    fn children(&self, path: &str) -> Result<Vec<Node>> {
        let nodes: Vec<Value> =
            serde_json::from_value(self.0.json(CHILDREN, json!({"path":path}))?)?;
        nodes.into_iter().map(parse_node).collect()
    }
    fn schema(&self, path: &str) -> Result<SchemaRef> {
        let response = self
            .0
            .call(SCHEMA, json!({"path":path}), None, None, None)?;
        if response.schema.release().is_none() {
            return Err(invalid("provider omitted Arrow schema"));
        }
        Ok(Arc::new(Schema::try_from(&response.schema)?))
    }
    fn metadata(&self, path: &str) -> Result<Metadata> {
        Ok(serde_json::from_value(
            self.0.json(METADATA, json!({"path":path}))?,
        )?)
    }
    fn scan(
        &self,
        path: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.scan_selected(path, &ScanSelection::default(), options, cancellation)
    }
    fn scan_columns(
        &self,
        path: &str,
        columns: &[String],
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.scan_selected(
            path,
            &ScanSelection {
                columns: Some(columns.to_vec()),
                row_offset: 0,
            },
            options,
            cancellation,
        )
    }
    fn scan_selected(
        &self,
        path: &str,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        if cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        let response = self.0.call(SCAN,json!({"path":path,"columns":selection.columns,"row_offset":selection.row_offset,"batch_size":options.batch_size,"row_limit":options.row_limit,"byte_limit":options.byte_limit}),None,None,None)?;
        let reader = RecordBatchStreamReader::try_new(response.stream)?;
        DecodedStream::new(
            reader.schema(),
            Box::new(reader.map(|r| r.map_err(Into::into))),
            options,
            cancellation,
        )
    }
    fn open_raw(&self, path: &str) -> Result<Box<dyn CodecReader>> {
        let response = self
            .0
            .call(OPEN_RAW, json!({"path":path}), None, None, None)?;
        response.handle.validate()?;
        Ok(Box::new(ForeignRaw(response.handle)))
    }
}
pub(crate) fn parse_node(value: Value) -> Result<Node> {
    fn facets(value: &Value) -> Result<std::collections::BTreeSet<Facet>> {
        let names: Vec<String> = serde_json::from_value(value.clone())?;
        names
            .iter()
            .map(|name| match name.as_str() {
                "children" => Ok(Facet::Children),
                "table" => Ok(Facet::Table),
                "raw" => Ok(Facet::Raw),
                "metadata" => Ok(Facet::Metadata),
                _ => Err(invalid("unknown node facet")),
            })
            .collect()
    }
    let node = Node {
        path: serde_json::from_value(value["path"].clone())?,
        facets: facets(&value["facets"])?,
        writable: facets(&value["writable"])?,
        native_format: serde_json::from_value::<Option<String>>(value["native_format"].clone())?
            .as_deref()
            .map(DataFormat::new)
            .transpose()?,
    };
    if !node.writable.is_subset(&node.facets) {
        return Err(invalid("writable facets must be present"));
    }
    Ok(node)
}
pub(super) struct ForeignRaw(pub Handle);
impl Read for ForeignRaw {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let response = self
            .0
            .call(READ, json!({"size":buffer.len()}), None, None, None)
            .map_err(io::Error::other)?;
        let bytes = response.payload.bytes();
        if bytes.len() > buffer.len() {
            return Err(io::Error::other("provider returned too many bytes"));
        }
        buffer[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    }
}
impl Seek for ForeignRaw {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let args = match position {
            SeekFrom::Start(n) => json!({"whence":"start","offset":n}),
            SeekFrom::Current(n) => json!({"whence":"current","offset":n}),
            SeekFrom::End(n) => json!({"whence":"end","offset":n}),
        };
        self.0
            .json(SEEK, args)
            .map_err(io::Error::other)?
            .as_u64()
            .ok_or_else(|| io::Error::other("invalid seek position"))
    }
}
struct ForeignSink(Handle);
impl DataSink for ForeignSink {
    type Options = Value;
    type Writer = RegisteredWriter;
    fn open_writer(
        &self,
        schema: SchemaRef,
        mode: WriteMode,
        options: Value,
    ) -> std::result::Result<RegisteredWriter, OperationError> {
        let result = (|| {
            let mode = match mode {
                WriteMode::Create => "create",
                WriteMode::Append => "append",
                WriteMode::Replace => "replace",
            };
            let response = self.0.call(
                OPEN_WRITER,
                json!({"mode":mode,"options":options}),
                None,
                Some(FFI_ArrowSchema::try_from(schema.as_ref())?),
                None,
            )?;
            response.handle.validate()?;
            let state = response.json()?;
            if response.schema.release().is_none() {
                return Err(invalid("provider omitted writer schema"));
            }
            let schema = Arc::new(Schema::try_from(&response.schema)?);
            Ok(RegisteredWriter::from_erased(Box::new(ForeignWriter {
                position: serde_json::from_value(state["position"].clone())?,
                progress_unit: serde_json::from_value(state["progress_unit"].clone())?,
                schema,
                handle: response.handle,
            })))
        })();
        result.map_err(operation_error)
    }
}
struct ForeignWriter {
    handle: Handle,
    schema: SchemaRef,
    position: u64,
    progress_unit: String,
}
impl ForeignWriter {
    fn call(
        &mut self,
        op: u32,
        args: Value,
        schema: Option<FFI_ArrowSchema>,
        array: Option<FFI_ArrowArray>,
    ) -> std::result::Result<Value, OperationError> {
        let result = (|| {
            let response = self.handle.call(op, args, None, schema, array)?;
            let state = response.json()?;
            self.position = serde_json::from_value(state["position"].clone())?;
            if state["progress_unit"].as_str() != Some(&self.progress_unit) {
                return Err(invalid("writer changed progress unit"));
            }
            Ok(state["value"].clone())
        })();
        if result.is_err() {
            // Observe state after a failed acknowledgement; never replay the operation.
            if let Ok(state) = self.handle.json(WRITER_STATE, json!({})) {
                if let Some(position) = state["position"].as_u64() {
                    self.position = position;
                }
            }
        }
        result.map_err(operation_error)
    }
}
impl DataWriter for ForeignWriter {
    type BatchReceipt = Value;
    type PublicationReceipt = Value;
    type RecoveryToken = std::result::Result<Value, OperationError>;
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
    fn progress_unit(&self) -> &str {
        &self.progress_unit
    }
    fn position(&self) -> u64 {
        self.position
    }
    fn recovery_token(&self) -> Self::RecoveryToken {
        self.handle
            .json(WRITER_STATE, json!({}))
            .map(|state| state["recovery_token"].clone())
            .map_err(operation_error)
    }
    fn write_batch(
        &mut self,
        position: u64,
        key: &str,
        batch: &RecordBatch,
    ) -> std::result::Result<Value, OperationError> {
        let (array, _) = to_ffi(&StructArray::from(batch.clone()).to_data())
            .map_err(|e| operation_error(e.into()))?;
        let schema = FFI_ArrowSchema::try_from(batch.schema().as_ref())
            .map_err(|e| operation_error(e.into()))?;
        self.call(
            WRITE_BATCH,
            json!({"expected_position":position,"key":key}),
            Some(schema),
            Some(array),
        )
    }
    fn flush(&mut self) -> std::result::Result<(), OperationError> {
        self.call(FLUSH, json!({}), None, None).map(|_| ())
    }
    fn commit(&mut self) -> std::result::Result<Value, OperationError> {
        self.call(COMMIT, json!({}), None, None)
    }
    fn finish(&mut self) -> std::result::Result<Value, OperationError> {
        self.call(FINISH, json!({}), None, None)
    }
    fn abort(&mut self) -> std::result::Result<(), OperationError> {
        self.call(ABORT, json!({}), None, None).map(|_| ())
    }
    fn close(&mut self) -> std::result::Result<(), OperationError> {
        self.call(CLOSE, json!({}), None, None).map(|_| ())
    }
    fn resolve(&mut self, action: RecoveryAction) -> std::result::Result<Value, OperationError> {
        self.call(
            RESOLVE,
            json!({"retry":matches!(action,RecoveryAction::Retry)}),
            None,
            None,
        )
    }
}
