//! Snapshot-local sharing of fully verified encoded parts.
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use bytes::Bytes;
use fsspec_rs::{ErrorKind, OperationError};

use crate::async_tables::ReadSource;
use crate::CancellationToken;

#[derive(Clone)]
struct Failure {
    kind: ErrorKind,
    message: String,
    retry_safe: bool,
}
impl From<OperationError> for Failure {
    fn from(error: OperationError) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
            retry_safe: error.retry_safe(),
        }
    }
}
impl From<Failure> for OperationError {
    fn from(error: Failure) -> Self {
        Self::Detailed {
            kind: error.kind,
            message: error.message,
            retry_safe: error.retry_safe,
        }
    }
}
fn invalid(message: &str) -> OperationError {
    OperationError::Detailed {
        kind: ErrorKind::Invalid,
        message: message.into(),
        retry_safe: false,
    }
}
struct Entry {
    index: usize,
    reservation: usize,
    waiters: usize,
    stop: CancellationToken,
    result: Option<Result<Arc<Vec<u8>>, Failure>>,
}
#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    bytes: usize,
}
pub(crate) struct PartCache {
    limit: usize,
    state: Mutex<State>,
    changed: Condvar,
}
struct SharedPart(Arc<Vec<u8>>);
impl AsRef<[u8]> for SharedPart {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}
impl PartCache {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        })
    }

    pub(crate) fn read(
        self: &Arc<Self>,
        index: usize,
        size: usize,
        source: &ReadSource,
        fetch: impl FnOnce(ReadSource) -> Result<Vec<u8>, OperationError> + Send + 'static,
    ) -> Result<Bytes, OperationError> {
        // The extra byte detects an object longer than its manifest entry.
        let reservation = size
            .checked_add(1)
            .ok_or_else(|| invalid("part size overflow"))?;
        if reservation > self.limit {
            return Err(invalid(
                "part exceeds snapshot cache budget (including one verification byte)",
            ));
        }
        let mut state = self.state.lock().unwrap();
        loop {
            source.check()?;
            if let Some(entry) = state.entries.iter_mut().find(|e| e.index == index) {
                if !entry.stop.is_cancelled() {
                    entry.waiters += 1;
                    break;
                }
            } else {
                // Keep live decoder buffers charged until their last reference is released.
                while state.bytes > self.limit - reservation || state.entries.len() >= 1024 {
                    let victim = state.entries.iter().position(|e| {
                        e.waiters == 0
                            && match &e.result {
                                Some(Ok(bytes)) => Arc::strong_count(bytes) == 1,
                                Some(Err(_)) => true,
                                None => false,
                            }
                    });
                    let Some(victim) = victim else { break };
                    state.bytes -= state.entries.remove(victim).reservation;
                }
                if state.bytes <= self.limit - reservation && state.entries.len() < 1024 {
                    let stop = CancellationToken::new();
                    let independent = source.independent(stop.clone());
                    state.entries.push(Entry {
                        index,
                        reservation,
                        waiters: 1,
                        stop,
                        result: None,
                    });
                    state.bytes += reservation;
                    let cache = self.clone();
                    let spawned = std::thread::Builder::new()
                        .name("manifest-part".into())
                        .spawn(move || {
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    fetch(independent)
                                }))
                                .unwrap_or_else(|_| Err(invalid("shared part reader panicked")))
                                .map(Arc::new)
                                .map_err(Failure::from);
                            let mut state = cache.state.lock().unwrap();
                            state
                                .entries
                                .iter_mut()
                                .find(|e| e.index == index)
                                .unwrap()
                                .result = Some(result);
                            cache.changed.notify_all();
                        });
                    if let Err(error) = spawned {
                        state.bytes -= state.entries.pop().unwrap().reservation;
                        self.changed.notify_all();
                        return Err(fsspec_rs::FsError::IoError(error).into());
                    }
                    break;
                }
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        loop {
            let position = state.entries.iter().position(|e| e.index == index).unwrap();
            let entry = &mut state.entries[position];
            let checked = source.check();
            if checked.is_err() || entry.result.is_some() {
                let result = checked
                    .and_then(|()| entry.result.as_ref().unwrap().clone().map_err(Into::into));
                if entry.waiters == 1 && entry.result.is_none() {
                    entry.stop.cancel();
                    // The final consumer drains the producer, including native file close.
                    while state
                        .entries
                        .iter()
                        .find(|e| e.index == index)
                        .unwrap()
                        .result
                        .is_none()
                    {
                        state = self.changed.wait(state).unwrap();
                    }
                }
                let position = state.entries.iter().position(|e| e.index == index).unwrap();
                let entry = &mut state.entries[position];
                entry.waiters -= 1;
                if entry.waiters == 0
                    && (entry.stop.is_cancelled()
                        || entry.result.as_ref().is_some_and(Result::is_err))
                {
                    state.bytes -= state.entries.remove(position).reservation;
                }
                self.changed.notify_all();
                return result.map(|bytes| Bytes::from_owner(SharedPart(bytes)));
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn source(cancel: CancellationToken) -> ReadSource {
        ReadSource::sync(Arc::new(fsspec_rs::MemoryFs::new())).cancellable(cancel)
    }
    fn until(mut condition: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < end, "shared read did not make progress");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn waiters(cache: &PartCache, count: usize) {
        until(|| {
            cache
                .state
                .lock()
                .unwrap()
                .entries
                .first()
                .is_some_and(|e| e.waiters == count)
        });
    }

    #[test]
    fn overlapping_consumers_share_a_read_and_cancel_independently() {
        let cache = PartCache::new(4);
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let thread = {
            let cache = cache.clone();
            let release = release.clone();
            let calls = calls.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                cache.read(0, 3, &source(cancel), move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    until(|| release.load(Ordering::SeqCst));
                    Ok(vec![1, 2, 3])
                })
            })
        };
        waiters(&cache, 1);
        let second = {
            let cache = cache.clone();
            std::thread::spawn(move || {
                cache.read(0, 3, &source(CancellationToken::new()), |_| {
                    panic!("duplicate read")
                })
            })
        };
        waiters(&cache, 2);
        cancel.cancel();
        assert_eq!(
            thread.join().unwrap().unwrap_err().kind(),
            ErrorKind::Cancelled
        );
        release.store(true, Ordering::SeqCst);
        assert_eq!(second.join().unwrap().unwrap().as_ref(), &[1, 2, 3]);
        assert_eq!(
            cache
                .read(0, 3, &source(CancellationToken::new()), |_| panic!(
                    "cache miss"
                ))
                .unwrap()
                .as_ref(),
            &[1, 2, 3]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn final_consumer_cancels_and_drains_producer_then_allows_retry() {
        let cache = PartCache::new(4);
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let thread = {
            let cache = cache.clone();
            let cancel = cancel.clone();
            let stopped = stopped.clone();
            std::thread::spawn(move || {
                cache.read(0, 3, &source(cancel), move |source| {
                    until(|| source.check().is_err());
                    stopped.store(true, Ordering::SeqCst);
                    source.check()?;
                    unreachable!()
                })
            })
        };
        waiters(&cache, 1);
        cancel.cancel();
        assert_eq!(
            thread.join().unwrap().unwrap_err().kind(),
            ErrorKind::Cancelled
        );
        assert!(stopped.load(Ordering::SeqCst));
        assert_eq!(cache.state.lock().unwrap().bytes, 0);
        assert_eq!(
            cache
                .read(0, 3, &source(CancellationToken::new()), |_| Ok(vec![
                    4, 5, 6
                ]))
                .unwrap()
                .as_ref(),
            &[4, 5, 6]
        );
    }

    #[test]
    fn live_buffers_hold_budget_and_failed_reads_are_not_cached() {
        let cache = PartCache::new(4);
        let bytes = cache
            .read(0, 3, &source(CancellationToken::new()), |_| {
                Ok(vec![1, 2, 3])
            })
            .unwrap();
        let clone = bytes.clone();
        drop(bytes);
        let cancel = CancellationToken::new();
        let blocked = {
            let cache = cache.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                cache.read(1, 3, &source(cancel), |_| panic!("budget was exceeded"))
            })
        };
        cancel.cancel();
        assert_eq!(
            blocked.join().unwrap().unwrap_err().kind(),
            ErrorKind::Cancelled
        );
        assert_eq!(cache.state.lock().unwrap().bytes, 4);
        drop(clone);
        let failure = cache
            .read(1, 3, &source(CancellationToken::new()), |_| {
                Err(OperationError::Detailed {
                    kind: ErrorKind::Unavailable,
                    message: "retry".into(),
                    retry_safe: true,
                })
            })
            .unwrap_err();
        assert_eq!(failure.kind(), ErrorKind::Unavailable);
        assert!(failure.retry_safe());
        assert_eq!(cache.state.lock().unwrap().bytes, 0);
        assert!(cache
            .read(1, 3, &source(CancellationToken::new()), |_| Ok(vec![
                4, 5, 6
            ]))
            .is_ok());
        assert_eq!(
            cache
                .read(2, 4, &source(CancellationToken::new()), |_| panic!(
                    "oversize read"
                ))
                .unwrap_err()
                .kind(),
            ErrorKind::Invalid
        );
    }

    #[test]
    fn producer_panics_release_reservations() {
        let cache = PartCache::new(4);
        assert!(cache
            .read(0, 3, &source(CancellationToken::new()), |_| panic!(
                "broken provider"
            ))
            .is_err());
        assert_eq!(cache.state.lock().unwrap().bytes, 0);
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn blocked_admission_resumes_when_the_decoder_releases_its_bytes() {
        let cache = PartCache::new(4);
        let source = ReadSource::sync(Arc::new(fsspec_rs::MemoryFs::new()));
        let held = cache.read(0, 3, &source, |_| Ok(vec![1, 2, 3])).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let waiting = {
            let cache = cache.clone();
            std::thread::spawn(move || {
                cache.read(1, 3, &source, move |_| {
                    send.send(()).unwrap();
                    Ok(vec![4, 5, 6])
                })
            })
        };
        assert!(receive.recv_timeout(Duration::from_millis(30)).is_err());
        drop(held);
        receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(waiting.join().unwrap().unwrap().as_ref(), &[4, 5, 6]);
        assert_eq!(cache.state.lock().unwrap().bytes, 4);
    }
}
