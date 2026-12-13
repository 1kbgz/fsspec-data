//! Native wheels use libfsspec. Direct builds keep the in-process Rust backend.
use fsspec_rs::async_files::{AsyncContext, AsyncFilesystem};
use fsspec_rs::{FsOptions, FsResult, OperationError, SharedFileSystem};

pub fn open(url: &str, options: &FsOptions) -> FsResult<(SharedFileSystem, String)> {
    #[cfg(feature = "capi")]
    {
        // Avoid caching credentials in the global URL registry.
        if let Some(path) = url.strip_prefix("s3://") {
            let bucket = path.split('/').next().unwrap_or_default();
            let (fs, _) = fsspec_sys::s3_with_objects(bucket, options)?;
            let path = fs.strip_protocol(url);
            return Ok((fs, path));
        }
        fsspec_sys::url_to_fs(url, options)
    }
    #[cfg(not(feature = "capi"))]
    fsspec_rs::FilesystemRegistry::default().url_to_fs_uncached(url, options)
}

pub fn s3(
    bucket: &str,
    options: &FsOptions,
    context: &AsyncContext,
) -> Result<AsyncFilesystem, OperationError> {
    #[cfg(feature = "capi")]
    {
        let fs = shared::Filesystem {
            inner: fsspec_sys::async_files::AsyncFilesystem::s3(bucket, options, None)?,
            context: context.clone(),
        };
        AsyncFilesystem::new(
            context,
            std::sync::Arc::new(fsspec_rs::async_io::ManagedDispatcher),
            std::sync::Arc::new(fs),
        )
    }
    #[cfg(not(feature = "capi"))]
    AsyncFilesystem::s3(bucket, options, context)
}

#[cfg(feature = "capi")]
mod shared {
    use super::*;
    use fsspec_rs::async_files::{AsyncFile, FileProvider, FilesystemProvider};
    use fsspec_rs::async_io::{Completion, Job, ManagedDispatcher, Value};
    use fsspec_sys::{
        async_files as ffi,
        async_io::{Operation, Value as Output},
    };
    use std::io::SeekFrom;
    use std::sync::Arc;

    pub(super) struct Filesystem {
        pub(super) inner: ffi::AsyncFilesystem,
        pub(super) context: AsyncContext,
    }

    struct File(ffi::AsyncFile);

    // The operation is a single-consumer future. Keep the completion (and its
    // byte reservation) until libfsspec has drained even on cancellation.
    fn forward(
        start: Result<Operation, OperationError>,
        completion: Completion,
        context: Option<AsyncContext>,
    ) {
        let mut operation = match start {
            Ok(operation) => operation,
            Err(error) => return completion.complete(Err(error)),
        };
        let (cancel, cancelled) = futures::channel::oneshot::channel();
        if let Err(error) = completion.on_cancel(
            Arc::new(ManagedDispatcher),
            Job::new(move || {
                let _ = cancel.send(());
            }),
        ) {
            return completion.complete(Err(error));
        }
        pyo3_async_runtimes::tokio::get_runtime().spawn(async move {
            let result = match futures::future::select(&mut operation, cancelled).await {
                futures::future::Either::Left((result, _)) => result,
                futures::future::Either::Right(_) => {
                    operation.cancel();
                    (&mut operation).await
                }
            };
            let drained = match operation.drain() {
                Ok(drain) => drain.await,
                Err(error) => Err(error),
            };
            completion.complete(result.and_then(|value| {
                drained?;
                Ok(match value {
                    Output::Unit => Value::Unit,
                    Output::Info(info) => Value::Info(info),
                    Output::Bytes(data) => Value::Bytes(data),
                    Output::Position(offset) => Value::Position(offset),
                    Output::File(file) => Value::File(AsyncFile::new(
                        &context.expect("only open_read returns a file"),
                        Arc::new(ManagedDispatcher),
                        Arc::new(File(file)),
                    )?),
                })
            }));
        });
    }

    impl FilesystemProvider for Filesystem {
        fn info(&self, path: &str, completion: Completion) {
            forward(self.inner.info(path, None), completion, None)
        }
        fn open_read(&self, path: &str, completion: Completion) {
            forward(
                self.inner.open_read(path, None),
                completion,
                Some(self.context.clone()),
            )
        }
        fn close(&self, completion: Completion) {
            forward(self.inner.close(None), completion, None)
        }
    }

    impl FileProvider for File {
        fn read(&self, bytes: usize, completion: Completion) {
            forward(self.0.read(bytes, None), completion, None)
        }
        fn seek(&self, position: SeekFrom, completion: Completion) {
            forward(self.0.seek(position, None), completion, None)
        }
        fn info(&self, completion: Completion) {
            forward(self.0.info(None), completion, None)
        }
        fn close(&self, completion: Completion) {
            forward(self.0.close(None), completion, None)
        }
    }
}
