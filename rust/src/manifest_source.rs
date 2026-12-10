//! One manifest table exposed through the common data-source facets.
use crate::{
    manifest::{ManifestReader, Selection},
    watch::{ManifestWatcher, WatchOptions, WatchPosition},
    *,
};
use arrow::datatypes::SchemaRef;
use std::time::Duration;

pub struct ManifestDataSource {
    reader: ManifestReader,
    source: String,
    path: String,
}
impl ManifestDataSource {
    pub fn new(
        reader: ManifestReader,
        source: impl Into<String>,
        path: impl Into<String>,
    ) -> Result<Self> {
        let source = source.into();
        if source.is_empty() {
            return Err(source_watch::invalid("manifest source identity is empty"));
        }
        Ok(Self {
            reader,
            source,
            path: path.into(),
        })
    }
    fn watch_options(&self, path: &str, request: &WatchRequest) -> Result<WatchOptions> {
        let start = request
            .start
            .as_ref()
            .map(|p| {
                if p.source != self.source || p.path != path {
                    return Err(source_watch::invalid(
                        "watch position belongs to a different source/path",
                    ));
                }
                let inner: WatchPosition = serde_json::from_value(p.cursor.clone())?;
                if position(&inner, path)? != *p {
                    return Err(source_watch::invalid(
                        "inconsistent manifest watch position",
                    ));
                }
                Ok(inner)
            })
            .transpose()?;
        Ok(WatchOptions {
            start,
            columns: request.columns.clone(),
            batch_size: request.batch_size,
            poll_interval: Duration::from_millis(request.poll_interval_ms),
            idle_timeout: request.idle_timeout_ms.map(Duration::from_millis),
        })
    }
    fn snapshot(&self, path: &str) -> Result<crate::manifest::Snapshot> {
        self.check(path)?;
        let snapshot = self.reader.read(Selection::Latest)?;
        if snapshot.manifest().deleted {
            return Err(fsspec_rs::FsError::NotFound(path.into()).into());
        }
        Ok(snapshot)
    }
    fn check(&self, path: &str) -> Result<()> {
        if path != self.path {
            return Err(fsspec_rs::FsError::NotFound(path.into()).into());
        }
        Ok(())
    }
}
fn position(source: &WatchPosition, path: &str) -> Result<SourcePosition> {
    Ok(SourcePosition {
        source: source.source.clone(),
        path: path.into(),
        generation: source.generation.to_string(),
        cursor: serde_json::to_value(source)?,
    })
}
struct Reader {
    watcher: ManifestWatcher,
    path: String,
}
impl WatchReader for Reader {
    fn next(&mut self) -> Result<WatchEvent> {
        match self.watcher.next().transpose()? {
            Some(item) => Ok(WatchEvent::Batch(SourceWatchBatch {
                position: position(&item.position, &self.path)?,
                batch: item.batch,
            })),
            None => Ok(WatchEvent::End(self.watcher.end_reason().ok_or_else(
                || source_watch::invalid("manifest watcher omitted end reason"),
            )?)),
        }
    }
    fn close(&mut self) -> Result<()> {
        self.watcher.cancellation_token().cancel();
        Ok(())
    }
}
impl DataSource for ManifestDataSource {
    fn describe(&self, path: &str) -> Result<Node> {
        self.snapshot(path)?;
        Ok(Node::new(
            path,
            [Facet::Table, Facet::Watch, Facet::Metadata],
        ))
    }
    fn schema(&self, path: &str) -> Result<SchemaRef> {
        Ok(std::sync::Arc::new(
            self.snapshot(path)?.manifest().schema.clone(),
        ))
    }
    fn metadata(&self, path: &str) -> Result<Metadata> {
        Ok(self.snapshot(path)?.state())
    }
    fn scan(
        &self,
        path: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.scan_selected(path, &ScanSelection::default(), options, cancellation)
    }
    fn scan_selected(
        &self,
        path: &str,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        std::sync::Arc::new(self.snapshot(path)?).scan(selection.clone(), options, cancellation)
    }
    fn watch_async(
        self: std::sync::Arc<Self>,
        path: String,
        request: WatchRequest,
        deadline: Option<std::time::Instant>,
        cancellation: CancellationToken,
    ) -> futures::future::BoxFuture<'static, Result<AsyncWatchStream>> {
        Box::pin(async move {
            self.check(&path)?;
            request.validate()?;
            // Worker cleanup cancels its own token, including on errors.
            // Keep that internal signal separate from consumer cancellation.
            let provider_cancel = CancellationToken::new();
            let token = provider_cancel.clone();
            let relay =
                source_watch::CancelRelay::new(cancellation.clone(), move || token.cancel())?;
            let watcher = crate::async_tables::AsyncManifestWatcher::new(
                self.reader.clone(),
                self.source.clone(),
                self.watch_options(&path, &request)?,
                crate::async_tables::AsyncTableOptions {
                    max_batch_bytes: request.max_batch_bytes,
                    deadline,
                    ..Default::default()
                },
                provider_cancel,
            )
            .await?;
            let initial = position(watcher.position(), &path)?;
            AsyncWatchStream::new(
                watcher.schema.clone(),
                Box::new(AsyncReader {
                    watcher,
                    path,
                    _relay: relay,
                }),
                initial,
                request,
                deadline,
                cancellation,
            )
        })
    }
    fn watch(
        &self,
        path: &str,
        request: WatchRequest,
        cancellation: CancellationToken,
    ) -> Result<WatchStream> {
        self.check(path)?;
        request.validate()?;
        let options = self.watch_options(path, &request)?;
        let watcher = ManifestWatcher::new(
            self.reader.clone(),
            self.source.clone(),
            options,
            cancellation.clone(),
        )?;
        let initial = position(watcher.position(), path)?;
        WatchStream::new(
            watcher.schema(),
            Box::new(Reader {
                watcher,
                path: path.into(),
            }),
            initial,
            request,
            cancellation,
        )
    }
}

struct AsyncReader {
    watcher: crate::async_tables::AsyncManifestWatcher,
    path: String,
    _relay: source_watch::CancelRelay,
}
impl AsyncWatchReader for AsyncReader {
    fn next(&mut self) -> futures::future::BoxFuture<'_, Result<WatchEvent>> {
        Box::pin(async move {
            match self.watcher.next().await? {
                Some(item) => Ok(WatchEvent::Batch(SourceWatchBatch {
                    position: position(&item.position, &self.path)?,
                    batch: item.batch,
                })),
                None => Ok(WatchEvent::End(self.watcher.end_reason().ok_or_else(
                    || source_watch::invalid("manifest watcher omitted end reason"),
                )?)),
            }
        })
    }
    fn close(&mut self) -> futures::future::BoxFuture<'_, Result<()>> {
        Box::pin(self.watcher.close())
    }
}
