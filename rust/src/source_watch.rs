//! Provider-neutral watches. Cursors are provider-owned, JSON-serializable checkpoints.
use crate::{watch::WatchEnd, CancellationToken, InterchangeError, Result};
use arrow::{array::RecordBatch, datatypes::SchemaRef};
use fsspec_rs::{ErrorKind, OperationError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePosition {
    pub source: String,
    pub path: String,
    pub generation: String,
    pub cursor: Value,
}
impl SourcePosition {
    pub fn validate(&self) -> Result<()> {
        if self.source.is_empty() || self.generation.is_empty() || self.cursor.is_null() {
            return Err(invalid(
                "watch position requires source, generation and cursor",
            ));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchRequest {
    pub start: Option<SourcePosition>,
    pub columns: Option<Vec<String>>,
    pub batch_size: usize,
    pub max_batch_bytes: usize,
    pub poll_interval_ms: u64,
    pub idle_timeout_ms: Option<u64>,
}
impl Default for WatchRequest {
    fn default() -> Self {
        Self {
            start: None,
            columns: None,
            batch_size: 1024,
            max_batch_bytes: 64 * 1024 * 1024,
            poll_interval_ms: 100,
            idle_timeout_ms: None,
        }
    }
}
impl WatchRequest {
    pub fn validate(&self) -> Result<()> {
        if self.batch_size == 0 || self.max_batch_bytes == 0 || self.poll_interval_ms == 0 {
            return Err(invalid(
                "watch limits and polling interval must be positive",
            ));
        }
        if let Some(start) = &self.start {
            start.validate()?;
        }
        Ok(())
    }
}
pub struct SourceWatchBatch {
    pub batch: RecordBatch,
    pub position: SourcePosition,
}
pub enum WatchEvent {
    Batch(SourceWatchBatch),
    End(WatchEnd),
}
/// Providers check cancellation between blocking calls, preserve cursors on error,
/// and return an explicit end reason. close must release pending reads.
pub trait WatchReader: Send {
    fn next(&mut self) -> Result<WatchEvent>;
    fn close(&mut self) -> Result<()>;
}
pub struct WatchStream {
    pub schema: SchemaRef,
    reader: Option<Box<dyn WatchReader>>,
    position: SourcePosition,
    end: Option<WatchEnd>,
    request: WatchRequest,
    cancellation: CancellationToken,
}
impl WatchStream {
    pub fn new(
        schema: SchemaRef,
        reader: Box<dyn WatchReader>,
        position: SourcePosition,
        request: WatchRequest,
        cancellation: CancellationToken,
    ) -> Result<Self> {
        let mut stream = Self {
            schema,
            reader: Some(reader),
            position,
            end: None,
            request,
            cancellation,
        };
        let valid = stream
            .request
            .validate()
            .and_then(|_| stream.position.validate())
            .and_then(|_| {
                if stream
                    .request
                    .start
                    .as_ref()
                    .is_some_and(|p| p != &stream.position)
                {
                    Err(invalid(
                        "provider did not resume the requested watch position",
                    ))
                } else {
                    Ok(())
                }
            });
        if let Err(e) = valid {
            let _ = stream.close();
            return Err(e);
        }
        Ok(stream)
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
    pub fn close(&mut self) -> Result<()> {
        self.cancellation.cancel();
        if self.end.is_none() {
            self.end = Some(WatchEnd::Cancelled);
        }
        self.release()
    }
    fn release(&mut self) -> Result<()> {
        self.reader.take().map_or(Ok(()), |mut r| r.close())
    }
    fn advance(&mut self) -> Result<Option<SourceWatchBatch>> {
        if self.cancellation.is_cancelled() {
            self.close()?;
            return Ok(None);
        }
        let event = self.reader.as_mut().unwrap().next()?;
        if self.cancellation.is_cancelled() {
            self.close()?;
            return Ok(None);
        }
        match event {
            WatchEvent::End(reason) => {
                self.end = Some(reason);
                self.release()?;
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
                    return Err(invalid(
                        "watch provider returned invalid progress, schema or batch limits",
                    ));
                }
                self.position = item.position.clone();
                Ok(Some(item))
            }
        }
    }
}
impl Iterator for WatchStream {
    type Item = Result<SourceWatchBatch>;
    fn next(&mut self) -> Option<Self::Item> {
        self.reader.as_ref()?;
        match self.advance() {
            Ok(item) => item.map(Ok),
            Err(e) => {
                let _ = self.release();
                Some(Err(e))
            }
        }
    }
}
impl Drop for WatchStream {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
pub(crate) fn invalid(message: &str) -> InterchangeError {
    OperationError::Detailed {
        kind: ErrorKind::Invalid,
        message: message.into(),
        retry_safe: false,
    }
    .into()
}

/// Forward cancellation across a provider boundary without locking a pending next call.
#[doc(hidden)]
pub struct CancelRelay(CancellationToken);
impl CancelRelay {
    pub fn new(
        cancel: CancellationToken,
        callback: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let stop = CancellationToken::new();
        let done = stop.clone();
        crate::async_source::Task::spawn(async move {
            tokio::select! {
                biased;
                _ = done.cancelled() => {},
                _ = cancel.cancelled() => { let _ = tokio::task::spawn_blocking(callback).await; }
            }
            Ok(())
        })?;
        Ok(Self(stop))
    }
}
impl Drop for CancelRelay {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
