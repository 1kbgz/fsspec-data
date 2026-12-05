use super::{
    asynchronous::{pending, wait, CancelOperation},
    dispatch::{object_response, Object},
    operation::*,
    *,
};
use crate::{
    async_source::{controlled, Task},
    *,
};
use arrow::{array::RecordBatchIterator, datatypes::Schema, ffi_stream::RecordBatchStreamReader};
use futures::future::BoxFuture;
use std::time::{Duration, Instant};

pub(super) struct Reader {
    stream: Arc<tokio::sync::Mutex<AsyncWatchStream>>,
    cancellation: CancellationToken,
}
impl Drop for Reader {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}
pub(super) fn open(source: Arc<dyn DataSource>, args: Value) -> Result<Response> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| invalid("missing path"))?
        .to_owned();
    let request: WatchRequest = serde_json::from_value(args["request"].clone())?;
    request.validate()?;
    let timeout: Option<u64> = serde_json::from_value(args["timeout_ms"].clone())?;
    let deadline = timeout
        .map(|t| {
            Instant::now()
                .checked_add(Duration::from_millis(t))
                .ok_or_else(|| invalid("timeout too large"))
        })
        .transpose()?;
    let cancellation = CancellationToken::new();
    let token = cancellation.clone();
    pending(
        Task::spawn(async move {
            let stream = AsyncWatchStream::open(source, path, request, deadline, token).await?;
            let schema = FFI_ArrowSchema::try_from(stream.schema.as_ref())?;
            let position = serde_json::to_value(stream.position())?;
            let mut response = object_response(
                Object::AsyncWatch(Arc::new(Reader {
                    cancellation: stream.cancellation_token(),
                    stream: Arc::new(tokio::sync::Mutex::new(stream)),
                })),
                position,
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
                .map_err(|_| invalid("async watch already has an outstanding operation"))?;
            pending(
                Task::spawn(async move {
                    match stream.next().await? {
                        Some(item) => {
                            let mut response = Response::value(json!({"position":item.position}))?;
                            response.stream =
                                FFI_ArrowArrayStream::new(Box::new(RecordBatchIterator::new(
                                    vec![Ok(item.batch)],
                                    stream.schema.clone(),
                                )));
                            Ok(response)
                        }
                        None => Response::value(
                            json!({"end":stream.end_reason().ok_or_else(|| invalid("watch ended without reason"))?}),
                        ),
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
        _ => Err(invalid("unknown async watch operation")),
    }
}
pub(super) async fn foreign_open(
    handle: &Handle,
    path: String,
    request: WatchRequest,
    deadline: Option<Instant>,
    cancellation: CancellationToken,
) -> Result<AsyncWatchStream> {
    request.validate()?;
    let timeout_ms = deadline.map(|d| {
        u64::try_from(d.saturating_duration_since(Instant::now()).as_millis()).unwrap_or(u64::MAX)
    });
    let mut operation = CancelOperation(
        handle
            .call(
                WATCH_ASYNC,
                json!({"path":path,"request":request,"timeout_ms":timeout_ms}),
                None,
                None,
                None,
            )?
            .handle,
        true,
    );
    let response = controlled(wait(&operation.0), &cancellation, deadline).await?;
    operation.1 = false;
    response.handle.validate()?;
    let payload = response.json();
    let reader = ForeignReader {
        handle: response.handle,
        pending: None,
        closed: false,
    };
    let schema = Arc::new(Schema::try_from(&response.schema)?);
    let position = serde_json::from_value(payload?)?;
    AsyncWatchStream::new(
        schema,
        Box::new(reader),
        position,
        request,
        deadline,
        cancellation,
    )
}
struct ForeignReader {
    handle: Handle,
    pending: Option<Handle>,
    closed: bool,
}
impl AsyncWatchReader for ForeignReader {
    fn next(&mut self) -> BoxFuture<'_, Result<WatchEvent>> {
        Box::pin(async move {
            self.pending = Some(
                self.handle
                    .call(ASYNC_NEXT, Value::Null, None, None, None)?
                    .handle,
            );
            let response = wait(self.pending.as_ref().unwrap()).await?;
            self.pending.take();
            let payload = response.json()?;
            if let Some(end) = payload.get("end") {
                return Ok(WatchEvent::End(serde_json::from_value(end.clone())?));
            }
            let position = serde_json::from_value(payload["position"].clone())?;
            let mut stream = RecordBatchStreamReader::try_new(response.stream)?;
            let batch = stream
                .next()
                .ok_or_else(|| invalid("watch omitted batch"))??;
            if stream.next().is_some() {
                return Err(invalid("watch returned multiple batches"));
            }
            Ok(WatchEvent::Batch(SourceWatchBatch { batch, position }))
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
    use crate::watch::WatchEnd;
    #[test]
    fn owned_operations_cancel_drain_and_release_watch() {
        futures::executor::block_on(async {
            for release in [false, true] {
                let (_, source, _) = crate::source_watch_tests::table();
                let source = super::super::dispatch::export(Object::Source(Arc::new(source)));
                let opening = source
                    .call(
                        WATCH_ASYNC,
                        json!({"path":"table","request":{"poll_interval_ms":1},"timeout_ms":null}),
                        None,
                        None,
                        None,
                    )
                    .unwrap()
                    .handle;
                let response = wait(&opening).await.unwrap();
                let initial = response.json().unwrap();
                assert_eq!(initial["path"], "table");
                let watch = response.handle;
                let first = watch
                    .call(ASYNC_NEXT, Value::Null, None, None, None)
                    .unwrap()
                    .handle;
                let first = wait(&first).await.unwrap();
                assert!(first.json().unwrap().get("position").is_some());
                let next = watch
                    .call(ASYNC_NEXT, Value::Null, None, None, None)
                    .unwrap()
                    .handle;
                assert!(watch
                    .call(ASYNC_NEXT, Value::Null, None, None, None)
                    .is_err());
                if release {
                    drop(watch);
                } else {
                    next.call(ASYNC_CANCEL, Value::Null, None, None, None)
                        .unwrap();
                    let close = watch
                        .call(ASYNC_CLOSE, Value::Null, None, None, None)
                        .unwrap()
                        .handle;
                    wait(&close).await.unwrap();
                }
                assert_eq!(
                    wait(&next).await.unwrap().json().unwrap()["end"],
                    serde_json::to_value(WatchEnd::Cancelled).unwrap()
                );
                assert!(next
                    .call(ASYNC_TAKE, Value::Null, None, None, None)
                    .is_err());
                let drain = next
                    .call(ASYNC_DRAIN, Value::Null, None, None, None)
                    .unwrap()
                    .handle;
                wait(&drain).await.unwrap();
            }
        });
    }
    #[test]
    fn foreign_watch_deadline_and_failed_open() {
        futures::executor::block_on(async {
            let (_, source, _) = crate::source_watch_tests::table();
            let source = super::super::dispatch::export(Object::Source(Arc::new(source)));
            let mut watch = foreign_open(
                &source,
                "table".into(),
                WatchRequest::default(),
                Some(Instant::now() + Duration::from_millis(100)),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            watch.next().await.unwrap().unwrap();
            let position = watch.position().clone();
            assert!(watch.next().await.is_err());
            assert_eq!(watch.position(), &position);
            watch.close().await.unwrap();
            assert!(foreign_open(
                &source,
                "missing".into(),
                WatchRequest::default(),
                None,
                CancellationToken::new()
            )
            .await
            .is_err());
        });
    }
}
