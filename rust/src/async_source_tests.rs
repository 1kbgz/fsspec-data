use super::*;
use arrow::array::Int64Array;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
fn batch() -> RecordBatch {
    RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![1, 2])) as _)]).unwrap()
}
struct Reader {
    reads: Arc<AtomicUsize>,
    closes: Arc<AtomicUsize>,
    delay: Duration,
}
impl AsyncBatchReader for Reader {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<RecordBatch>>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            futures_timer::Delay::new(self.delay).await;
            Ok(Some(batch()))
        })
    }
    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}
#[test]
fn demand_limits_cancellation_and_deadlines() {
    futures::executor::block_on(async {
        let reads = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        let mut stream = AsyncSourceStream::new(
            batch().schema(),
            Box::new(Reader {
                reads: reads.clone(),
                closes: closes.clone(),
                delay: Duration::ZERO,
            }),
            SourceScanOptions {
                max_batch_bytes: 1,
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert!(matches!(
            stream.next().await,
            Err(InterchangeError::ByteLimitExceeded { .. })
        ));
        assert!(stream.next().await.unwrap().is_none());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        stream.close().await.unwrap();
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        let token = CancellationToken::new();
        token.cancel();
        assert!(matches!(
            controlled(futures::future::pending::<Result<()>>(), &token, None).await,
            Err(InterchangeError::StreamCancelled)
        ));
        assert!(matches!(
            controlled(
                futures::future::pending::<Result<()>>(),
                &CancellationToken::new(),
                Some(Instant::now() + Duration::from_millis(5))
            )
            .await,
            Err(InterchangeError::StreamDeadlineExceeded)
        ));
    });
}
struct SyncSource;
impl DataSource for SyncSource {
    fn describe(&self, path: &str) -> Result<crate::Node> {
        Ok(crate::Node::new(path, [crate::Facet::Table]))
    }
    fn schema(&self, _: &str) -> Result<SchemaRef> {
        Ok(batch().schema())
    }
    fn scan(
        &self,
        _: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        DecodedStream::new(
            batch().schema(),
            Box::new(vec![Ok(batch())].into_iter()),
            options,
            cancellation,
        )
    }
}
#[test]
fn synchronous_provider_retains_request_semantics_without_caller_runtime() {
    futures::executor::block_on(async {
        let source: Arc<dyn DataSource> = Arc::new(SyncSource);
        let mut stream = source
            .scan_async(
                "rows".into(),
                ScanRequest {
                    columns: Some(vec![]),
                    row_offset: 1,
                    filter: None,
                },
                SourceScanOptions::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let batch = stream.next().await.unwrap().unwrap();
        assert_eq!(batch.num_rows(), 1);
        assert_eq!(batch.num_columns(), 0);
        assert!(stream.next().await.unwrap().is_none());
        stream.close().await.unwrap();
    });
}
#[test]
fn cancelling_one_scan_does_not_cancel_another() {
    futures::executor::block_on(async {
        let source = Arc::new(SyncSource);
        let token = CancellationToken::new();
        let mut first = source
            .clone()
            .scan_async(
                "rows".into(),
                ScanRequest::default(),
                SourceScanOptions::default(),
                token.clone(),
            )
            .await
            .unwrap();
        let mut second = source
            .scan_async(
                "rows".into(),
                ScanRequest::default(),
                SourceScanOptions::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        token.cancel();
        assert!(matches!(
            first.next().await,
            Err(InterchangeError::StreamCancelled)
        ));
        assert_eq!(second.next().await.unwrap().unwrap().num_rows(), 2);
        first.close().await.unwrap();
        second.close().await.unwrap();
    });
}
#[test]
fn close_drains_a_cancelled_blocking_read() {
    struct SlowSource(
        Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        std::sync::mpsc::Sender<()>,
    );
    impl DataSource for SlowSource {
        fn describe(&self, _: &str) -> Result<crate::Node> {
            unreachable!()
        }
        fn schema(&self, _: &str) -> Result<SchemaRef> {
            Ok(batch().schema())
        }
        fn scan(
            &self,
            _: &str,
            options: StreamOptions,
            token: CancellationToken,
        ) -> Result<DecodedStream> {
            let receive = self.0.lock().unwrap().take().unwrap();
            let send = self.1.clone();
            DecodedStream::new(
                batch().schema(),
                Box::new(std::iter::once_with(move || {
                    send.send(()).unwrap();
                    receive.recv().unwrap();
                    Ok(batch())
                })),
                options,
                token,
            )
        }
    }
    let (release, receive) = std::sync::mpsc::channel();
    let (started, wait_started) = std::sync::mpsc::channel();
    let token = CancellationToken::new();
    let control = token.clone();
    let thread = std::thread::spawn(move || {
        wait_started.recv().unwrap();
        control.cancel();
        std::thread::sleep(Duration::from_millis(20));
        release.send(()).unwrap();
    });
    futures::executor::block_on(async {
        let source = Arc::new(SlowSource(Arc::new(Mutex::new(Some(receive))), started));
        let mut stream = source
            .scan_async(
                "rows".into(),
                ScanRequest::default(),
                SourceScanOptions::default(),
                token,
            )
            .await
            .unwrap();
        assert!(matches!(
            stream.next().await,
            Err(InterchangeError::StreamCancelled)
        ));
        stream.close().await.unwrap();
    });
    thread.join().unwrap();
}

#[test]
fn dropping_a_legacy_stream_does_not_run_cleanup_on_caller() {
    struct Cleanup {
        started: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl Iterator for Cleanup {
        type Item = Result<RecordBatch>;
        fn next(&mut self) -> Option<Self::Item> {
            None
        }
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            self.started.send(()).unwrap();
            self.release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
    let (started, receive) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let token = CancellationToken::new();
    let decoded = DecodedStream::new(
        batch().schema(),
        Box::new(Cleanup {
            started,
            release: wait,
        }),
        StreamOptions::default(),
        token.clone(),
    )
    .unwrap();
    let reader = BlockingReader {
        reader: Arc::new(Mutex::new(Some(decoded))),
        pending: None,
        closed: false,
    };
    let stream = AsyncSourceStream::new(
        batch().schema(),
        Box::new(reader),
        SourceScanOptions::default(),
        token,
    )
    .unwrap();
    drop(stream);
    receive.recv_timeout(Duration::from_secs(5)).unwrap();
    release.send(()).unwrap();
}
