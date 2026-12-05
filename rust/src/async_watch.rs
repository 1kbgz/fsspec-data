//! Demand-driven watches with provider-owned cursors and executors.
use crate::{
    async_source::{blocking, controlled, Task},
    source_watch::{invalid, CancelRelay},
    watch::WatchEnd,
    CancellationToken, DataSource, InterchangeError, Result, SourcePosition, SourceWatchBatch,
    WatchEvent, WatchRequest, WatchStream,
};
use arrow::datatypes::SchemaRef;
use fsspec_rs::async_io::Operation;
use futures::future::BoxFuture;
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

/// Dropping next stops delivery. close drains outstanding work; Drop initiates
/// cleanup without blocking. Providers may use their own executor.
pub trait AsyncWatchReader: Send {
    fn next(&mut self) -> BoxFuture<'_, Result<WatchEvent>>;
    fn close(&mut self) -> BoxFuture<'_, Result<()>>;
}

struct CancelOnDrop(Option<CancellationToken>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = &self.0 {
            token.cancel();
        }
    }
}

pub struct AsyncWatchStream {
    pub schema: SchemaRef,
    reader: Box<dyn AsyncWatchReader>,
    position: SourcePosition,
    end: Option<WatchEnd>,
    request: WatchRequest,
    deadline: Option<Instant>,
    cancellation: CancellationToken,
    finished: bool,
    closed: bool,
}
impl AsyncWatchStream {
    /// Open a provider watch with cancellation and an absolute deadline.
    pub async fn open(
        source: Arc<dyn DataSource>,
        path: String,
        request: WatchRequest,
        deadline: Option<Instant>,
        cancellation: CancellationToken,
    ) -> Result<Self> {
        request.validate()?;
        let mut guard = CancelOnDrop(Some(cancellation.clone()));
        let stream = controlled(
            source.watch_async(path, request, deadline, cancellation.clone()),
            &cancellation,
            deadline,
        )
        .await?;
        guard.0.take();
        Ok(stream)
    }

    pub fn new(
        schema: SchemaRef,
        reader: Box<dyn AsyncWatchReader>,
        position: SourcePosition,
        request: WatchRequest,
        deadline: Option<Instant>,
        cancellation: CancellationToken,
    ) -> Result<Self> {
        request.validate()?;
        position.validate()?;
        if request.start.as_ref().is_some_and(|p| p != &position) {
            return Err(invalid(
                "provider did not resume the requested watch position",
            ));
        }
        Ok(Self {
            schema,
            reader,
            position,
            end: None,
            request,
            deadline,
            cancellation,
            finished: false,
            closed: false,
        })
    }
    pub fn position(&self) -> &SourcePosition {
        &self.position
    }
    pub fn end_reason(&self) -> Option<WatchEnd> {
        self.end
    }
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }
    /// At most one batch is requested. Dropping this future terminates delivery;
    /// close must still be awaited to drain cleanup. Only returned batches advance position.
    pub async fn next(&mut self) -> Result<Option<SourceWatchBatch>> {
        if self.finished {
            return Ok(None);
        }
        self.finished = true;
        let mut guard = CancelOnDrop(Some(self.cancellation.clone()));
        let result = controlled(self.reader.next(), &self.cancellation, self.deadline).await;
        let event = match result {
            Ok(event) => event,
            Err(InterchangeError::StreamCancelled) => {
                self.end = Some(WatchEnd::Cancelled);
                return Ok(None);
            }
            Err(error) => {
                self.cancellation.cancel();
                return Err(error);
            }
        };
        match event {
            WatchEvent::End(reason) => {
                self.end = Some(reason);
                self.close().await?;
                Ok(None)
            }
            WatchEvent::Batch(item) => {
                item.position.validate()?;
                if item.position.source != self.position.source
                    || item.position.path != self.position.path
                    || item.position == self.position
                    || item.batch.schema() != self.schema
                    || item.batch.num_rows() == 0
                    || item.batch.num_rows() > self.request.batch_size
                    || item.batch.get_array_memory_size() > self.request.max_batch_bytes
                {
                    self.cancellation.cancel();
                    return Err(invalid(
                        "watch provider returned invalid progress, schema or batch limits",
                    ));
                }
                self.position = item.position.clone();
                guard.0.take();
                self.finished = false;
                Ok(Some(item))
            }
        }
    }
    pub async fn close(&mut self) -> Result<()> {
        self.cancellation.cancel();
        self.finished = true;
        self.end.get_or_insert(WatchEnd::Cancelled);
        if !self.closed {
            self.reader.close().await?;
            self.closed = true;
        }
        Ok(())
    }
}
impl Drop for AsyncWatchStream {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

struct BlockingReader {
    cancellation: CancellationToken,
    _relay: CancelRelay,
    reader: Arc<Mutex<Option<WatchStream>>>,
    pending: Option<Operation>,
    closed: bool,
}
impl AsyncWatchReader for BlockingReader {
    fn next(&mut self) -> BoxFuture<'_, Result<WatchEvent>> {
        let reader = self.reader.clone();
        let task = Task::spawn(async move {
            tokio::task::spawn_blocking(move || {
                let mut guard = reader.lock().unwrap();
                let reader = guard.as_mut().ok_or_else(|| invalid("watch is closed"))?;
                match reader.next().transpose()? {
                    Some(item) => Ok(WatchEvent::Batch(item)),
                    None => Ok(WatchEvent::End(
                        reader
                            .end_reason()
                            .ok_or_else(|| invalid("watch ended without reason"))?,
                    )),
                }
            })
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?
        });
        match task {
            Ok(task) => {
                self.pending = Some(task.operation.clone());
                Box::pin(task.wait())
            }
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }
    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        self.cancellation.cancel();
        Box::pin(async move {
            if let Some(operation) = &self.pending {
                operation.drain().await;
            }
            self.pending.take();
            let reader = self.reader.clone();
            blocking(move || {
                reader
                    .lock()
                    .unwrap()
                    .take()
                    .map_or(Ok(()), |mut r| r.close())
            })
            .await?;
            self.closed = true;
            Ok(())
        })
    }
}
impl Drop for BlockingReader {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if self.closed {
            return;
        }
        let reader = self.reader.clone();
        let pending = self.pending.take();
        let _ = Task::spawn(async move {
            if let Some(operation) = pending {
                operation.drain().await;
            }
            blocking(move || {
                reader.lock().unwrap().take();
                Ok(())
            })
            .await
        });
    }
}
/// Run a synchronous watch on managed workers; never block the caller's executor.
pub fn watch_sync_async<S: DataSource + ?Sized + 'static>(
    source: Arc<S>,
    path: String,
    request: WatchRequest,
    deadline: Option<Instant>,
    cancellation: CancellationToken,
) -> BoxFuture<'static, Result<AsyncWatchStream>> {
    Box::pin(async move {
        request.validate()?;
        let mut guard = CancelOnDrop(Some(cancellation.clone()));
        let token = cancellation.clone();
        let provider_cancel = CancellationToken::new();
        let provider_token = provider_cancel.clone();
        let relay = CancelRelay::new(cancellation.clone(), move || provider_token.cancel())?;
        let stream = controlled(
            blocking(move || {
                let stream = source.watch(&path, request.clone(), provider_cancel.clone())?;
                let position = stream.position().clone();
                AsyncWatchStream::new(
                    stream.schema.clone(),
                    Box::new(BlockingReader {
                        cancellation: provider_cancel,
                        _relay: relay,
                        reader: Arc::new(Mutex::new(Some(stream))),
                        pending: None,
                        closed: false,
                    }),
                    position,
                    request,
                    deadline,
                    token,
                )
            }),
            &cancellation,
            deadline,
        )
        .await?;
        guard.0.take();
        Ok(stream)
    })
}
