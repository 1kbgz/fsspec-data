//! Demand-driven scans for registered data sources.
use crate::{
    CancellationToken, DataSource, DecodedStream, InterchangeError, Result, ScanRequest,
    StreamOptions,
};
use arrow::{array::RecordBatch, datatypes::SchemaRef};
use fsspec_rs::async_io::{Dispatcher, Job, Kind, ManagedDispatcher, Operation, Value};
use futures::{future::BoxFuture, FutureExt};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

/// Limits on returned batches. Provider allocations and caller-retained batches
/// are outside this budget. There is at most one requested batch per stream.
#[derive(Clone, Copy, Debug)]
pub struct SourceScanOptions {
    pub stream: StreamOptions,
    pub max_batch_bytes: usize,
    pub deadline: Option<Instant>,
}
impl Default for SourceScanOptions {
    fn default() -> Self {
        Self {
            stream: StreamOptions::default(),
            max_batch_bytes: 64 * 1024 * 1024,
            deadline: None,
        }
    }
}
impl SourceScanOptions {
    pub fn validate(&self) -> Result<()> {
        if self.stream.batch_size == 0 {
            return Err(InterchangeError::InvalidBatchSize);
        }
        if self.max_batch_bytes == 0 {
            return Err(fsspec_rs::FsError::InvalidArgument(
                "max_batch_bytes must be positive".into(),
            )
            .into());
        }
        Ok(())
    }
}

/// Provider-owned async reader. Futures may use the provider's own executor.
/// Dropping a next future must stop delivery; close must wait for outstanding
/// work and release resources. Drop must initiate cleanup without blocking.
pub trait AsyncBatchReader: Send {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<RecordBatch>>>;
    fn close(&mut self) -> BoxFuture<'_, Result<()>>;
}

pub struct AsyncSourceStream {
    pub schema: SchemaRef,
    reader: Box<dyn AsyncBatchReader>,
    options: SourceScanOptions,
    cancellation: CancellationToken,
    finished: bool,
    closed: bool,
    rows: usize,
    bytes: usize,
}
impl AsyncSourceStream {
    pub fn new(
        schema: SchemaRef,
        reader: Box<dyn AsyncBatchReader>,
        options: SourceScanOptions,
        cancellation: CancellationToken,
    ) -> Result<Self> {
        options.validate()?;
        Ok(Self {
            schema,
            reader,
            options,
            cancellation,
            finished: false,
            closed: false,
            rows: 0,
            bytes: 0,
        })
    }
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }
    /// Dropping this future terminates the stream. Call close to drain cleanup.
    pub async fn next(&mut self) -> Result<Option<RecordBatch>> {
        if self.finished {
            return Ok(None);
        }
        self.finished = true;
        if self.cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        if self.options.deadline.is_some_and(|t| Instant::now() >= t) {
            return Err(InterchangeError::StreamDeadlineExceeded);
        }
        let result = controlled(
            self.reader.next(),
            &self.cancellation,
            self.options.deadline,
        )
        .await;
        let Some(batch) = result? else {
            return Ok(None);
        };
        if batch.schema() != self.schema {
            return Err(fsspec_rs::FsError::InvalidArgument(
                "async provider changed schema".into(),
            )
            .into());
        }
        let bytes = batch.get_array_memory_size();
        if bytes > self.options.max_batch_bytes {
            return Err(InterchangeError::ByteLimitExceeded {
                limit: self.options.max_batch_bytes,
                attempted: bytes,
            });
        }
        if batch.num_rows() > self.options.stream.batch_size {
            return Err(fsspec_rs::FsError::InvalidArgument(
                "async provider exceeded batch_size".into(),
            )
            .into());
        }
        self.rows = self.rows.saturating_add(batch.num_rows());
        self.bytes = self.bytes.saturating_add(bytes);
        if self.options.stream.row_limit.is_some_and(|n| self.rows > n)
            || self
                .options
                .stream
                .byte_limit
                .is_some_and(|n| self.bytes > n)
        {
            return Err(fsspec_rs::FsError::InvalidArgument(
                "async provider exceeded output limits".into(),
            )
            .into());
        }
        self.finished = false;
        Ok(Some(batch))
    }
    /// Cancellation is immediate; cleanup may wait for a blocking legacy call.
    pub async fn close(&mut self) -> Result<()> {
        self.cancellation.cancel();
        self.finished = true;
        if self.closed {
            return Ok(());
        }
        self.reader.close().await?;
        self.closed = true;
        Ok(())
    }
}
impl Drop for AsyncSourceStream {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

pub(crate) async fn controlled<T>(
    future: impl std::future::Future<Output = Result<T>>,
    cancellation: &CancellationToken,
    deadline: Option<Instant>,
) -> Result<T> {
    let timeout = async {
        match deadline {
            Some(t) => futures_timer::Delay::new(t.saturating_duration_since(Instant::now())).await,
            None => futures::future::pending().await,
        }
    };
    futures::pin_mut!(future, timeout);
    if cancellation.is_cancelled() {
        return Err(InterchangeError::StreamCancelled);
    }
    if deadline.is_some_and(|t| Instant::now() >= t) {
        return Err(InterchangeError::StreamDeadlineExceeded);
    }
    let result = futures::select_biased! {
        _ = cancellation.cancelled().fuse() => return Err(InterchangeError::StreamCancelled),
        _ = timeout.fuse() => return Err(InterchangeError::StreamDeadlineExceeded),
        result = future.fuse() => result,
    }?;
    if cancellation.is_cancelled() {
        return Err(InterchangeError::StreamCancelled);
    }
    if deadline.is_some_and(|t| Instant::now() >= t) {
        return Err(InterchangeError::StreamDeadlineExceeded);
    }
    Ok(result)
}

// Use fsspec-rs' managed runtime and operation lifetime/notification contract.
// Arrow results remain owned by fsspec-data rather than entering fsspec-rs.
pub(crate) struct Task<T> {
    pub operation: Operation,
    result: Arc<Mutex<Option<Result<T>>>>,
}
impl<T: Send + 'static> Task<T> {
    pub fn spawn(
        future: impl std::future::Future<Output = Result<T>> + Send + 'static,
    ) -> Result<Self> {
        let (operation, completion) = Operation::new(Kind::Unit, 0, None)?;
        let result = Arc::new(Mutex::new(None));
        let output = result.clone();
        ManagedDispatcher
            .post(Job::new(move || {
                tokio::spawn(async move {
                    *output.lock().unwrap() = Some(future.await);
                    completion.complete(Ok(Value::Unit));
                });
            }))
            .map_err(|(error, _)| error)?;
        Ok(Self { operation, result })
    }
    pub fn take(&self) -> Result<T> {
        self.operation.take()??;
        self.result.lock().unwrap().take().ok_or_else(|| {
            fsspec_rs::FsError::InvalidArgument("async result already taken".into())
        })?
    }
    pub async fn wait(self) -> Result<T> {
        self.operation.clone().await?;
        self.operation.drain().await;
        self.result
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| fsspec_rs::FsError::InvalidArgument("missing async result".into()))?
    }
}
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    Task::spawn(async move {
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?
    })?
    .wait()
    .await
}

struct BlockingReader {
    reader: Arc<Mutex<Option<DecodedStream>>>,
    pending: Option<Operation>,
    closed: bool,
}
impl AsyncBatchReader for BlockingReader {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<RecordBatch>>> {
        let reader = self.reader.clone();
        let task = Task::spawn(async move {
            tokio::task::spawn_blocking(move || match reader.lock().unwrap().as_mut() {
                Some(reader) => reader.next().transpose(),
                None => Ok(None),
            })
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?
        });
        match task {
            Ok(task) => {
                self.pending = Some(task.operation.clone());
                Box::pin(task.wait())
            }
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }
    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if let Some(operation) = &self.pending {
                operation.drain().await;
            }
            self.pending.take();
            let reader = self.reader.clone();
            blocking(move || {
                reader.lock().unwrap().take();
                Ok(())
            })
            .await?;
            self.closed = true;
            Ok(())
        })
    }
}
impl Drop for BlockingReader {
    fn drop(&mut self) {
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
/// Adapt a synchronous provider without running its callbacks on the caller's executor.
pub fn scan_sync_async<S: DataSource + ?Sized + 'static>(
    source: Arc<S>,
    path: String,
    request: ScanRequest,
    options: SourceScanOptions,
    cancellation: CancellationToken,
) -> BoxFuture<'static, Result<AsyncSourceStream>> {
    Box::pin(async move {
        options.validate()?;
        let token = cancellation.clone();
        let open = blocking(move || {
            let stream = source.scan_request(&path, &request, options.stream, token.clone())?;
            AsyncSourceStream::new(
                stream.schema.clone(),
                Box::new(BlockingReader {
                    reader: Arc::new(Mutex::new(Some(stream))),
                    pending: None,
                    closed: false,
                }),
                options,
                token,
            )
        });
        controlled(open, &cancellation, options.deadline).await
    })
}

#[cfg(test)]
#[path = "async_source_tests.rs"]
mod tests;
