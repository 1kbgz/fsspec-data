use super::{operation::*, *};
use crate::{
    sink::{DataSink, DataWriter, RecoveryAction, WriteMode},
    *,
};
use arrow::{
    array::{Array, RecordBatch, StructArray},
    datatypes::{Schema, SchemaRef},
    ffi::to_ffi,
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
    let capabilities = super::scans::Capabilities::parse(
        response
            .json()?
            .get("scan_request")
            .cloned()
            .unwrap_or(Value::Null),
    )?;
    Ok((
        Arc::new(ForeignSource {
            async_watching: response.json()?.get("async_watch").and_then(Value::as_u64) == Some(1),
            watching: response.json()?.get("watch").and_then(Value::as_u64) == Some(1),
            async_arrays: response.json()?["async_array"].as_u64() == Some(1),
            arrays: response.json()?.get("array").and_then(Value::as_u64) == Some(1),
            asynchronous: response.json()?.get("async_scan").and_then(Value::as_u64) == Some(1),
            handle: response.handle,
            capabilities,
        }),
        path,
    ))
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
pub(super) struct ForeignSourceFactory(pub Handle, pub Option<String>);
impl DataSourceFactory for ForeignSourceFactory {
    fn open(&self, url: &str, options: &FsOptions) -> Result<OpenedSource> {
        open_source(&self.0, CREATE, url, options)
    }
    fn storage_options_schema(&self) -> Option<&str> {
        self.1.as_deref()
    }
}
pub(super) struct ForeignSinkFactory(pub Handle, pub Option<String>);
impl DataSinkFactory for ForeignSinkFactory {
    fn open(&self, url: &str, options: &FsOptions) -> Result<RegisteredSink> {
        open_sink(&self.0, CREATE, url, options)
    }
    fn storage_options_schema(&self) -> Option<&str> {
        self.1.as_deref()
    }
}
struct ForeignSource {
    async_watching: bool,
    watching: bool,
    arrays: bool,
    async_arrays: bool,
    asynchronous: bool,
    handle: Handle,
    capabilities: Option<super::scans::Capabilities>,
}
fn array_response(response: Response, options: ArrayReadOptions) -> Result<ArrayBlock> {
    let mut stream = arrow::ffi_stream::RecordBatchStreamReader::try_new(response.stream)?;
    let batch = stream
        .next()
        .ok_or_else(|| invalid("array provider omitted tensor"))??;
    if stream.next().is_some() {
        return Err(invalid("array provider returned multiple tensors"));
    }
    let block = ArrayBlock::from_tensor(&batch)?;
    options.check(&block.info)?;
    Ok(block)
}
impl DataSource for ForeignSource {
    fn watch_async(
        self: Arc<Self>,
        path: String,
        request: WatchRequest,
        deadline: Option<std::time::Instant>,
        cancellation: CancellationToken,
    ) -> futures::future::BoxFuture<'static, Result<AsyncWatchStream>> {
        if !self.async_watching {
            return crate::async_watch::watch_sync_async(
                self,
                path,
                request,
                deadline,
                cancellation,
            );
        }
        Box::pin(async move {
            super::async_watches::foreign_open(&self.handle, path, request, deadline, cancellation)
                .await
        })
    }

    fn watch(
        &self,
        path: &str,
        request: WatchRequest,
        cancellation: CancellationToken,
    ) -> Result<WatchStream> {
        if !self.watching {
            return Err(InterchangeError::FacetNotSupported {
                path: path.into(),
                facet: "watch",
            });
        }
        super::watches::foreign(&self.handle, path, request, cancellation)
    }

    fn array_info(&self, path: &str) -> Result<ArrayInfo> {
        if !self.arrays {
            return Err(InterchangeError::FacetNotSupported {
                path: path.into(),
                facet: "array",
            });
        }
        let info: ArrayInfo =
            serde_json::from_value(self.handle.json(ARRAY_INFO, json!({"path":path}))?)?;
        info.validate()?;
        Ok(info)
    }
    fn read_array_async(
        self: std::sync::Arc<Self>,
        path: String,
        selection: crate::ArraySelection,
        options: crate::ArrayReadOptions,
        control: crate::ArrayReadControl,
    ) -> futures::future::BoxFuture<'static, Result<crate::ArrayBlock>> {
        if !self.async_arrays {
            return crate::async_arrays::read_sync(self, path, selection, options, control);
        }
        Box::pin(async move {
            control.check()?;
            let timeout_ms = control.deadline.map(|d| {
                u64::try_from(
                    d.saturating_duration_since(std::time::Instant::now())
                        .as_millis(),
                )
                .unwrap_or(u64::MAX)
            });
            let args = json!({"path": path, "selection": selection, "options": options, "timeout_ms": timeout_ms});
            let handle = self
                .handle
                .call(READ_ARRAY_ASYNC, args, None, None, None)?
                .handle;
            let mut op = super::asynchronous::CancelOperation(handle, true);
            let response = control.wait(super::asynchronous::wait(&op.0)).await;
            if control.check().is_err() {
                op.0.call(ASYNC_CANCEL, Value::Null, None, None, None)?;
                let drain =
                    op.0.call(ASYNC_DRAIN, Value::Null, None, None, None)?
                        .handle;
                super::asynchronous::wait(&drain).await?;
            }
            op.1 = false;
            let response = response?;
            array_response(response, options)
        })
    }

    fn read_array(
        &self,
        path: &str,
        selection: &ArraySelection,
        options: ArrayReadOptions,
    ) -> Result<ArrayBlock> {
        if !self.arrays {
            return Err(InterchangeError::FacetNotSupported {
                path: path.into(),
                facet: "array",
            });
        }
        let response = self.handle.call(
            READ_ARRAY,
            json!({"path":path,"selection":selection,"options":options}),
            None,
            None,
            None,
        )?;
        array_response(response, options)
    }

    fn scan_async(
        self: Arc<Self>,
        path: String,
        request: ScanRequest,
        options: SourceScanOptions,
        cancellation: CancellationToken,
    ) -> futures::future::BoxFuture<'static, Result<AsyncSourceStream>> {
        if !self.asynchronous {
            return crate::async_source::scan_sync_async(
                self,
                path,
                request,
                options,
                cancellation,
            );
        }
        Box::pin(async move {
            super::asynchronous::foreign_open(&self.handle, path, request, options, cancellation)
                .await
        })
    }

    fn describe(&self, path: &str) -> Result<Node> {
        parse_node(self.handle.json(DESCRIBE, json!({"path":path}))?)
    }
    fn children(&self, path: &str) -> Result<Vec<Node>> {
        let nodes: Vec<Value> =
            serde_json::from_value(self.handle.json(CHILDREN, json!({"path":path}))?)?;
        nodes.into_iter().map(parse_node).collect()
    }
    fn schema(&self, path: &str) -> Result<SchemaRef> {
        let response = self
            .handle
            .call(SCHEMA, json!({"path":path}), None, None, None)?;
        if response.schema.release().is_none() {
            return Err(invalid("provider omitted Arrow schema"));
        }
        Ok(Arc::new(Schema::try_from(&response.schema)?))
    }
    fn metadata(&self, path: &str) -> Result<Metadata> {
        Ok(serde_json::from_value(
            self.handle.json(METADATA, json!({"path":path}))?,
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
        let response = self.handle.call(SCAN,json!({"path":path,"columns":selection.columns,"row_offset":selection.row_offset,"batch_size":options.batch_size,"row_limit":options.row_limit,"byte_limit":options.byte_limit}),None,None,None)?;
        super::scans::stream(response, options, cancellation)
    }
    fn scan_request(
        &self,
        path: &str,
        request: &ScanRequest,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        if cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        request.validate(self.schema(path)?.as_ref())?;
        let capabilities = self.capabilities.as_ref().filter(|c| c.version == 1);
        let plan = request.filter.as_ref().map(|filter| {
            filter.partition(&|filter| capabilities.is_some_and(|c| c.accepts(filter)))
        });
        let accepted = plan.as_ref().and_then(|p| p.accepted.clone());
        let residual = plan.and_then(|p| p.residual);
        if capabilities.is_none() || (request.filter.is_some() && accepted.is_none()) {
            let stream = self.scan_selected(
                path,
                &request.read_selection(),
                StreamOptions {
                    row_limit: None,
                    byte_limit: None,
                    ..options
                },
                cancellation.clone(),
            )?;
            return request.apply(stream, options, cancellation);
        }
        let local = ScanRequest {
            filter: residual,
            ..request.clone()
        };
        let (remote, remote_options) = if local.filter.is_some() {
            (
                ScanRequest {
                    columns: local.read_selection().columns,
                    row_offset: 0,
                    filter: accepted,
                },
                StreamOptions {
                    row_limit: None,
                    byte_limit: None,
                    ..options
                },
            )
        } else {
            (request.clone(), options)
        };
        if cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        let response = self.handle.call(
            SCAN_REQUEST,
            json!({"path":path,"request":remote,
            "batch_size":remote_options.batch_size,"row_limit":remote_options.row_limit,
            "byte_limit":remote_options.byte_limit}),
            None,
            None,
            None,
        )?;
        let stream = super::scans::stream(response, remote_options, cancellation.clone())?;
        if local.filter.is_some() {
            local.apply(stream, options, cancellation)
        } else {
            Ok(stream)
        }
    }
    fn open_raw(&self, path: &str) -> Result<Box<dyn CodecReader>> {
        let response = self
            .handle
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
                "array" => Ok(Facet::Array),
                "watch" => Ok(Facet::Watch),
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

#[cfg(test)]
#[path = "scan_tests.rs"]
mod scan_tests;
