//! Cancellation and deadline for one array selection.
use crate::{async_source::blocking, *};
use futures::future::BoxFuture;
use std::{sync::Arc, time::Instant};

#[derive(Clone, Default)]
pub struct ArrayReadControl {
    pub cancellation: CancellationToken,
    pub deadline: Option<Instant>,
}
impl ArrayReadControl {
    pub(crate) fn on_worker(
        self,
        work: impl FnOnce(Self) -> Result<ArrayBlock> + Send + 'static,
    ) -> BoxFuture<'static, Result<ArrayBlock>> {
        Box::pin(async move {
            struct Cancel(CancellationToken);
            impl Drop for Cancel {
                fn drop(&mut self) {
                    self.0.cancel();
                }
            }
            let token = self.cancellation.child();
            let _guard = Cancel(token.clone());
            let control = Self {
                cancellation: token,
                deadline: self.deadline,
            };
            blocking(move || {
                control.check()?;
                let block = work(control.clone())?;
                control.check()?;
                Ok(block)
            })
            .await
        })
    }

    pub fn check(&self) -> Result<()> {
        if self.cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(InterchangeError::StreamDeadlineExceeded);
        }
        Ok(())
    }
    pub async fn wait<T>(&self, future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        crate::async_source::controlled(future, &self.cancellation, self.deadline).await
    }
}

pub fn read_sync<S: DataSource + ?Sized + 'static>(
    source: Arc<S>,
    path: String,
    selection: ArraySelection,
    options: ArrayReadOptions,
    control: ArrayReadControl,
) -> BoxFuture<'static, Result<ArrayBlock>> {
    control.on_worker(move |_| {
        let block = source.read_array(&path, &selection, options)?;
        options.check(block.info())?;
        Ok(block)
    })
}
