use crate::{
    source_watch_tests::{batch, table},
    watch::WatchEnd,
    *,
};
use futures::{
    future::{BoxFuture, Either},
    FutureExt,
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[test]
fn manifest_async_resume_completion_and_bounds() {
    futures::executor::block_on(async {
        let (_, source, mut writer) = table();
        let source = Arc::new(source);
        let request = WatchRequest {
            batch_size: 1,
            ..Default::default()
        };
        let mut stream = source
            .clone()
            .watch_async(
                "table".into(),
                request.clone(),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let first = stream.next().await.unwrap().unwrap();
        stream.close().await.unwrap();
        writer.write_batch(2, "second", &batch(&[3])).unwrap();
        writer.finish().unwrap();
        let mut stream = source
            .clone()
            .watch_async(
                "table".into(),
                WatchRequest {
                    start: Some(first.position),
                    ..request
                },
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut count = 0;
        while let Some(item) = stream.next().await.unwrap() {
            count += item.batch.num_rows();
        }
        assert_eq!(count, 2);
        assert_eq!(stream.end_reason(), Some(WatchEnd::Complete));
        stream.close().await.unwrap();
        let mut stream = source
            .watch_async(
                "table".into(),
                WatchRequest {
                    max_batch_bytes: 1,
                    ..Default::default()
                },
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let initial = stream.position().clone();
        assert!(stream.next().await.is_err());
        assert_eq!(stream.position(), &initial);
        stream.close().await.unwrap();
    });
}
struct Reader {
    calls: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    block: bool,
    invalid: bool,
}
fn position(cursor: u64) -> SourcePosition {
    SourcePosition {
        source: "fixture".into(),
        path: "rows".into(),
        generation: "1".into(),
        cursor: cursor.into(),
    }
}
impl AsyncWatchReader for Reader {
    fn next(&mut self) -> BoxFuture<'_, Result<WatchEvent>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.block {
                futures::future::pending::<()>().await;
            }
            Ok(WatchEvent::Batch(SourceWatchBatch {
                batch: batch(&[1]),
                position: position(if self.invalid { 0 } else { 1 }),
            }))
        })
    }
    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}
#[test]
fn cancellation_deadline_dropped_next_and_validation_preserve_cursor() {
    futures::executor::block_on(async {
        for mode in ["cancel", "deadline", "drop", "invalid", "bytes", "deliver"] {
            let calls = Arc::new(AtomicUsize::new(0));
            let closed = Arc::new(AtomicUsize::new(0));
            let token = CancellationToken::new();
            let mut stream = AsyncWatchStream::new(
                batch(&[1]).schema(),
                Box::new(Reader {
                    calls: calls.clone(),
                    closed: closed.clone(),
                    block: matches!(mode, "cancel" | "deadline" | "drop"),
                    invalid: mode == "invalid",
                }),
                position(0),
                WatchRequest {
                    max_batch_bytes: if mode == "bytes" { 1 } else { 1024 },
                    ..Default::default()
                },
                (mode == "deadline").then(|| Instant::now() + Duration::from_millis(5)),
                token.clone(),
            )
            .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            if mode == "drop" || mode == "cancel" {
                let mut next = Box::pin(stream.next());
                assert!(next.as_mut().now_or_never().is_none());
                if mode == "cancel" {
                    token.cancel();
                    assert!(next.await.unwrap().is_none());
                } else {
                    drop(next);
                    assert!(token.is_cancelled());
                }
            } else if mode == "deliver" {
                assert_eq!(stream.next().await.unwrap().unwrap().position, position(1));
                assert_eq!(stream.position(), &position(1));
            } else {
                assert!(stream.next().await.is_err());
            }
            if mode != "deliver" {
                assert_eq!(stream.position(), &position(0));
            }
            stream.close().await.unwrap();
            stream.close().await.unwrap();
            assert_eq!(closed.load(Ordering::SeqCst), 1);
            assert!(stream.next().await.unwrap().is_none());
        }
    });
}
#[test]
fn managed_sync_watch_cancellation_drains_without_advancing() {
    futures::executor::block_on(async {
        let (_, source, _) = table();
        let token = CancellationToken::new();
        let mut stream = async_watch::watch_sync_async(
            Arc::new(source),
            "table".into(),
            WatchRequest {
                poll_interval_ms: 1,
                ..Default::default()
            },
            None,
            token.clone(),
        )
        .await
        .unwrap();
        stream.next().await.unwrap().unwrap();
        let checkpoint = stream.position().clone();
        {
            let next = stream.next();
            futures::pin_mut!(next);
            let delay = futures_timer::Delay::new(Duration::from_millis(5));
            futures::pin_mut!(delay);
            assert!(matches!(
                futures::future::select(next.as_mut(), delay).await,
                Either::Right(_)
            ));
            token.cancel();
            assert!(next.await.unwrap().is_none());
        }
        stream.close().await.unwrap();
        assert_eq!(stream.position(), &checkpoint);
        assert_eq!(stream.end_reason(), Some(WatchEnd::Cancelled));
    });
}

#[test]
fn opening_error_is_not_hidden_by_adapter_cleanup() {
    struct Unsupported;
    impl DataSource for Unsupported {
        fn describe(&self, path: &str) -> Result<Node> {
            Ok(Node::new(path, []))
        }
    }
    futures::executor::block_on(async {
        let error = AsyncWatchStream::open(
            Arc::new(Unsupported),
            "rows".into(),
            WatchRequest::default(),
            None,
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(error, InterchangeError::FacetNotSupported { .. }));
        let token = CancellationToken::new();
        let error = crate::async_source::controlled(
            async {
                token.cancel();
                Err::<(), _>(crate::source_watch::invalid("provider failed"))
            },
            &token,
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("provider failed"));
    });
}

#[test]
fn managed_sync_completion_keeps_provider_end_reason() {
    futures::executor::block_on(async {
        let (_, source, mut writer) = table();
        writer.finish().unwrap();
        let mut stream = async_watch::watch_sync_async(
            Arc::new(source),
            "table".into(),
            WatchRequest::default(),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap().batch.num_rows(), 2);
        assert!(stream.next().await.unwrap().is_none());
        assert_eq!(stream.end_reason(), Some(WatchEnd::Complete));
        stream.close().await.unwrap();
    });
}
