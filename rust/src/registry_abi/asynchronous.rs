use super::{
    dispatch::{export, object_response, Object},
    operation::*,
    *,
};
use crate::{
    async_source::{controlled, Task},
    AsyncBatchReader, AsyncSourceStream, CancellationToken, ScanRequest, SourceScanOptions,
    StreamOptions,
};
use arrow::{
    array::{RecordBatch, RecordBatchIterator},
    datatypes::Schema,
    ffi_stream::RecordBatchStreamReader,
};
use fsspec_rs::async_io::{Job, ManagedDispatcher};
use futures::{channel::oneshot, future::BoxFuture};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) struct Pending {
    task: Task<Response>,
    cancellation: CancellationToken,
}
pub(super) struct Reader {
    stream: Arc<tokio::sync::Mutex<AsyncSourceStream>>,
    cancellation: CancellationToken,
}
pub(super) fn pending(task: Task<Response>, cancellation: CancellationToken) -> Result<Response> {
    object_response(
        Object::AsyncOperation(Pending { task, cancellation }),
        Value::Null,
    )
}
pub(super) fn operation(pending_op: &Pending, op: u32, child: Option<&Handle>) -> Result<Response> {
    let task = &pending_op.task;
    match op {
        ASYNC_STATE => Response::value(
            json!({"state":task.operation.state(),"quiescent":task.operation.is_quiescent()}),
        ),
        ASYNC_TAKE => task.take(),
        ASYNC_CANCEL => {
            pending_op.cancellation.cancel();
            Response::value(Value::Null)
        }
        ASYNC_SUBSCRIBE => {
            let callback = unsafe {
                child
                    .ok_or_else(|| invalid("missing notification handle"))?
                    .retain_foreign()?
            };
            task.operation.subscribe(
                Arc::new(ManagedDispatcher),
                Job::new(move || {
                    let _ = callback.call(ASYNC_READY, Value::Null, None, None, None);
                }),
            )?;
            Response::value(Value::Null)
        }
        ASYNC_DRAIN => {
            let operation = task.operation.clone();
            pending(
                Task::spawn(async move {
                    operation.drain().await;
                    Response::value(Value::Null)
                })?,
                CancellationToken::new(),
            )
        }
        _ => Err(invalid("unknown async operation")),
    }
}
pub(super) fn open(source: Arc<dyn crate::DataSource>, args: Value) -> Result<Response> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| invalid("missing path"))?
        .to_owned();
    let request = serde_json::from_value(args["request"].clone())?;
    let timeout: Option<u64> = serde_json::from_value(args["timeout_ms"].clone())?;
    let options = SourceScanOptions {
        stream: StreamOptions {
            batch_size: serde_json::from_value(args["batch_size"].clone())?,
            row_limit: serde_json::from_value(args["row_limit"].clone())?,
            byte_limit: serde_json::from_value(args["byte_limit"].clone())?,
        },
        max_batch_bytes: serde_json::from_value(args["max_batch_bytes"].clone())?,
        deadline: timeout
            .map(|t| {
                Instant::now()
                    .checked_add(Duration::from_millis(t))
                    .ok_or_else(|| invalid("timeout too large"))
            })
            .transpose()?,
    };
    options.validate()?;
    let cancellation = CancellationToken::new();
    let token = cancellation.clone();
    pending(
        Task::spawn(async move {
            let stream = controlled(
                source.scan_async(path, request, options, token.clone()),
                &token,
                options.deadline,
            )
            .await?;
            let schema = FFI_ArrowSchema::try_from(stream.schema.as_ref())?;
            let mut response = object_response(
                Object::AsyncStream(Arc::new(Reader {
                    cancellation: stream.cancellation_token(),
                    stream: Arc::new(tokio::sync::Mutex::new(stream)),
                })),
                Value::Null,
            )?;
            response.schema = schema;
            Ok(response)
        })?,
        cancellation,
    )
}
pub(super) fn read(reader: Arc<Reader>, op: u32) -> Result<Response> {
    match op {
        ASYNC_NEXT => {
            let mut stream = reader
                .stream
                .clone()
                .try_lock_owned()
                .map_err(|_| invalid("async scan already has an outstanding operation"))?;
            pending(
                Task::spawn(async move {
                    match stream.next().await? {
                        None => Response::value(json!({"end":true})),
                        Some(batch) => {
                            let schema = batch.schema();
                            Ok(Response {
                                payload: Buffer::new(b"{\"end\":false}".to_vec()),
                                stream: FFI_ArrowArrayStream::new(Box::new(
                                    RecordBatchIterator::new(vec![Ok(batch)], schema),
                                )),
                                ..Response::default()
                            })
                        }
                    }
                })?,
                reader.cancellation.clone(),
            )
        }
        ASYNC_CLOSE => {
            reader.cancellation.cancel();
            pending(
                Task::spawn(async move {
                    reader.stream.lock().await.close().await?;
                    Response::value(Value::Null)
                })?,
                CancellationToken::new(),
            )
        }
        _ => Err(invalid("unknown async stream operation")),
    }
}

// Imported operations retain their callback until notification or release.
pub(super) async fn wait(handle: &Handle) -> Result<Response> {
    let (send, receive) = oneshot::channel();
    let callback = export(Object::AsyncNotify(Mutex::new(Some(send))));
    handle.call(ASYNC_SUBSCRIBE, Value::Null, Some(&callback), None, None)?;
    drop(callback);
    receive
        .await
        .map_err(|_| invalid("async provider dropped notification"))?;
    handle.call(ASYNC_TAKE, Value::Null, None, None, None)
}
pub(super) struct CancelOperation(pub Handle, pub bool);
impl Drop for CancelOperation {
    fn drop(&mut self) {
        if !self.1 {
            return;
        }
        let _ = self.0.call(ASYNC_CANCEL, Value::Null, None, None, None);
    }
}
pub(super) async fn foreign_open(
    handle: &Handle,
    path: String,
    request: ScanRequest,
    options: SourceScanOptions,
    cancellation: CancellationToken,
) -> Result<AsyncSourceStream> {
    options.validate()?;
    let timeout_ms = options.deadline.map(|d| {
        u64::try_from(d.saturating_duration_since(Instant::now()).as_millis()).unwrap_or(u64::MAX)
    });
    let mut operation = CancelOperation(handle.call(SCAN_ASYNC, json!({"path":path,"request":request,
        "batch_size":options.stream.batch_size,"row_limit":options.stream.row_limit,"byte_limit":options.stream.byte_limit,
        "max_batch_bytes":options.max_batch_bytes,"timeout_ms":timeout_ms}), None, None, None)?.handle, true);
    let response = controlled(wait(&operation.0), &cancellation, options.deadline).await?;
    operation.1 = false;
    response.handle.validate()?;
    let schema = Arc::new(Schema::try_from(&response.schema)?);
    AsyncSourceStream::new(
        schema,
        Box::new(ForeignReader {
            handle: response.handle,
            pending: None,
            closed: false,
        }),
        options,
        cancellation,
    )
}
struct ForeignReader {
    handle: Handle,
    pending: Option<Handle>,
    closed: bool,
}
impl AsyncBatchReader for ForeignReader {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<RecordBatch>>> {
        Box::pin(async move {
            let operation = self
                .handle
                .call(ASYNC_NEXT, Value::Null, None, None, None)?
                .handle;
            self.pending = Some(operation);
            let response = wait(self.pending.as_ref().unwrap()).await?;
            self.pending.take();
            if response.json()?["end"] == true {
                return Ok(None);
            }
            let mut stream = RecordBatchStreamReader::try_new(response.stream)?;
            let batch = stream
                .next()
                .ok_or_else(|| invalid("missing async batch"))??;
            if stream.next().is_some() {
                return Err(invalid("async response contains multiple batches"));
            }
            Ok(Some(batch))
        })
    }
    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.closed {
                return Ok(());
            }
            if let Some(operation) = &self.pending {
                operation.call(ASYNC_CANCEL, Value::Null, None, None, None)?;
                let drain = operation
                    .call(ASYNC_DRAIN, Value::Null, None, None, None)?
                    .handle;
                wait(&drain).await?;
            }
            self.pending.take();
            let operation = self
                .handle
                .call(ASYNC_CLOSE, Value::Null, None, None, None)?
                .handle;
            wait(&operation).await?;
            self.closed = true;
            Ok(())
        })
    }
}
impl Drop for ForeignReader {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if let Some(operation) = &self.pending {
            let _ = operation.call(ASYNC_CANCEL, Value::Null, None, None, None);
        }
        let _ = self.handle.call(ASYNC_CLOSE, Value::Null, None, None, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Int64Array;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Source(Arc<AtomicUsize>);
    struct Batches(Arc<AtomicUsize>);
    fn batch() -> RecordBatch {
        RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![1])) as _)]).unwrap()
    }
    impl crate::DataSource for Source {
        fn describe(&self, path: &str) -> Result<crate::Node> {
            Ok(crate::Node::new(path, [crate::Facet::Table]))
        }
        fn scan_async(
            self: Arc<Self>,
            _: String,
            _: ScanRequest,
            options: SourceScanOptions,
            cancellation: CancellationToken,
        ) -> BoxFuture<'static, Result<AsyncSourceStream>> {
            Box::pin(async move {
                AsyncSourceStream::new(
                    batch().schema(),
                    Box::new(Batches(self.0.clone())),
                    options,
                    cancellation,
                )
            })
        }
    }
    impl AsyncBatchReader for Batches {
        fn next(&mut self) -> BoxFuture<'_, Result<Option<RecordBatch>>> {
            Box::pin(async {
                futures::future::pending::<()>().await;
                Ok(Some(batch()))
            })
        }
        fn close(&mut self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                futures_timer::Delay::new(Duration::from_millis(5)).await;
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }
    #[test]
    fn operation_ownership_cancellation_and_close() {
        futures::executor::block_on(async {
            let closed = Arc::new(AtomicUsize::new(0));
            let source = export(Object::Source(Arc::new(Source(closed.clone()))));
            let args = json!({"path":"rows","request":{},"batch_size":1,"row_limit":null,"byte_limit":null,"max_batch_bytes":1024,"timeout_ms":null});
            let opening = source
                .call(SCAN_ASYNC, args, None, None, None)
                .unwrap()
                .handle;
            let stream = wait(&opening).await.unwrap().handle;
            assert!(opening
                .call(ASYNC_TAKE, Value::Null, None, None, None)
                .is_err());
            let next = stream
                .call(ASYNC_NEXT, Value::Null, None, None, None)
                .unwrap()
                .handle;
            assert!(stream
                .call(ASYNC_NEXT, Value::Null, None, None, None)
                .is_err());
            assert!(next
                .call(ASYNC_TAKE, Value::Null, None, None, None)
                .is_err());
            next.call(ASYNC_CANCEL, Value::Null, None, None, None)
                .unwrap();
            let error = wait(&next).await.err().unwrap();
            assert!(
                matches!(error, crate::InterchangeError::Operation(ref e) if e.kind() == ErrorKind::Cancelled)
            );
            let drain = next
                .call(ASYNC_DRAIN, Value::Null, None, None, None)
                .unwrap()
                .handle;
            wait(&drain).await.unwrap();
            assert_eq!(closed.load(Ordering::SeqCst), 0);
            for _ in 0..2 {
                let close = stream
                    .call(ASYNC_CLOSE, Value::Null, None, None, None)
                    .unwrap()
                    .handle;
                wait(&close).await.unwrap();
                assert_eq!(closed.load(Ordering::SeqCst), 1);
            }
        });
    }
    #[test]
    fn imported_cancellation_deadline_and_drop_close_the_provider() {
        futures::executor::block_on(async {
            for timeout in [false, true] {
                let closed = Arc::new(AtomicUsize::new(0));
                let source = export(Object::Source(Arc::new(Source(closed.clone()))));
                let token = CancellationToken::new();
                let options = SourceScanOptions {
                    deadline: timeout.then(|| Instant::now() + Duration::from_millis(10)),
                    ..Default::default()
                };
                let mut stream = foreign_open(
                    &source,
                    "rows".into(),
                    ScanRequest::default(),
                    options,
                    token.clone(),
                )
                .await
                .unwrap();
                {
                    let next = stream.next();
                    futures::pin_mut!(next);
                    if !timeout {
                        let delay = futures_timer::Delay::new(Duration::from_millis(1));
                        futures::pin_mut!(delay);
                        assert!(matches!(
                            futures::future::select(next.as_mut(), delay).await,
                            futures::future::Either::Right(_)
                        ));
                        token.cancel();
                    }
                    assert!(next.await.is_err());
                }
                stream.close().await.unwrap();
                stream.close().await.unwrap();
                assert_eq!(closed.load(Ordering::SeqCst), 1);
            }
            let closed = Arc::new(AtomicUsize::new(0));
            let source = export(Object::Source(Arc::new(Source(closed.clone()))));
            let stream = foreign_open(
                &source,
                "rows".into(),
                ScanRequest::default(),
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            drop(stream);
            let cleanup = async {
                while closed.load(Ordering::SeqCst) == 0 {
                    futures_timer::Delay::new(Duration::from_millis(1)).await;
                }
            };
            let timeout = futures_timer::Delay::new(Duration::from_secs(2));
            futures::pin_mut!(cleanup, timeout);
            assert!(matches!(
                futures::future::select(cleanup, timeout).await,
                futures::future::Either::Left(_)
            ));
        });
    }
}
