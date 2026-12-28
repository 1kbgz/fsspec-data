//! Owned C handles for sharing data registries across independently linked modules.
//!
//! Handles use ABI version 1. Calls borrow UTF-8 JSON arguments and an optional
//! child handle. Arrow inputs transfer ownership, including on error. Responses
//! own their buffers, handles and Arrow outputs. Release them in the producing
//! module through the supplied callbacks. Providers must support concurrent calls;
//! individual writers and raw files serialize their operations.
mod adapters;
mod async_watches;
mod asynchronous;
mod codecs;
mod discovery;
mod dispatch;
mod extensions;
mod renderers;
mod scans;
#[cfg(test)]
mod tests;
mod watches;

pub use discovery::{protocols, registered, set_discovery, storage_options_schema, Discovery};

use crate::{DataSinkFactory, DataSourceFactory, OpenedSource, RegisteredSink, Result};
use arrow::{
    ffi::{FFI_ArrowArray, FFI_ArrowSchema},
    ffi_stream::FFI_ArrowArrayStream,
};
use fsspec_rs::{ErrorKind, FsOptions, OperationError};
use serde_json::{json, Value};
use std::{
    ffi::c_void,
    ptr,
    sync::{Arc, OnceLock},
};

pub const ABI_VERSION: u32 = 1;
/// Operation numbers are scoped by handle kind. Unknown operations fail.
pub mod operation {
    pub const SET_DISCOVERY: u32 = 120;
    pub const DISCOVER: u32 = 121;
    pub const IS_REGISTERED: u32 = 122;
    pub const GET_FACTORY: u32 = 123;
    pub const STORAGE_OPTIONS_SCHEMA: u32 = 124;
    pub const WATCH: u32 = 29;
    pub const WATCH_ASYNC: u32 = 113;
    pub const WATCH_NEXT: u32 = 110;
    pub const WATCH_CANCEL: u32 = 111;
    pub const WATCH_CLOSE: u32 = 112;
    pub const SCAN_ASYNC: u32 = 100;
    pub const ASYNC_NEXT: u32 = 101;
    pub const ASYNC_CLOSE: u32 = 102;
    pub const ASYNC_STATE: u32 = 103;
    pub const ASYNC_TAKE: u32 = 104;
    pub const ASYNC_CANCEL: u32 = 105;
    pub const ASYNC_SUBSCRIBE: u32 = 106;
    pub const ASYNC_DRAIN: u32 = 107;
    pub const ASYNC_READY: u32 = 108;
    pub const REGISTER_VIEW_RENDERER: u32 = 90;
    pub const GET_VIEW_RENDERER: u32 = 91;
    pub const VIEW_RENDERERS: u32 = 92;
    pub const RENDER_VIEW: u32 = 93;
    pub const REGISTER_SCHEMA_FORMAT: u32 = 70;
    pub const GET_SCHEMA_FORMAT: u32 = 71;
    pub const SCHEMA_FORMATS: u32 = 72;
    pub const REGISTER_SCHEMA_PROVIDER: u32 = 73;
    pub const GET_SCHEMA_PROVIDER: u32 = 74;
    pub const SCHEMA_PROVIDERS: u32 = 75;
    pub const REGISTER_CONVERTER: u32 = 76;
    pub const GET_CONVERTER: u32 = 77;
    pub const CONVERTERS: u32 = 78;
    pub const DECODE_SCHEMA: u32 = 80;
    pub const FETCH_SCHEMA: u32 = 81;
    pub const CONVERT: u32 = 82;

    pub const REGISTER_SOURCE: u32 = 1;
    pub const REGISTER_SINK: u32 = 2;
    pub const OPEN_SOURCE: u32 = 3;
    pub const OPEN_SINK: u32 = 4;
    pub const SOURCES: u32 = 5;
    pub const SINKS: u32 = 6;
    pub const REGISTER_CODEC: u32 = 7;
    pub const GET_CODEC: u32 = 8;
    pub const CODECS: u32 = 9;
    pub const CREATE: u32 = 10;
    pub const CODEC_FROM_PATH: u32 = 11;
    pub const CONFIGURE_CODEC: u32 = 65;
    pub const CODEC_INFO: u32 = 60;
    pub const DECODE: u32 = 61;
    pub const INFER_SCHEMA: u32 = 62;
    pub const START_CODEC_WRITER: u32 = 63;
    pub const WRITE: u32 = 64;
    pub const DESCRIBE: u32 = 20;
    pub const CHILDREN: u32 = 21;
    pub const METADATA: u32 = 22;
    pub const SCHEMA: u32 = 23;
    pub const SCAN: u32 = 24;
    pub const OPEN_RAW: u32 = 25;
    pub const SCAN_REQUEST: u32 = 26;
    pub const ARRAY_INFO: u32 = 27;
    pub const READ_ARRAY_ASYNC: u32 = 114;
    pub const READ_ARRAY: u32 = 28;
    pub const OPEN_WRITER: u32 = 30;
    pub const WRITER_STATE: u32 = 40;
    pub const WRITE_BATCH: u32 = 41;
    pub const FLUSH: u32 = 42;
    pub const COMMIT: u32 = 43;
    pub const FINISH: u32 = 44;
    pub const ABORT: u32 = 45;
    pub const CLOSE: u32 = 46;
    pub const RESOLVE: u32 = 47;
    pub const READ: u32 = 50;
    pub const SEEK: u32 = 51;
}

#[repr(C)]
pub struct Buffer {
    data: *const u8,
    len: usize,
    private_data: *mut c_void,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
}
impl Default for Buffer {
    fn default() -> Self {
        Self {
            data: ptr::null(),
            len: 0,
            private_data: ptr::null_mut(),
            release: None,
        }
    }
}
impl Drop for Buffer {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            unsafe { release(self.private_data) }
        }
    }
}
impl Buffer {
    fn new(bytes: Vec<u8>) -> Self {
        unsafe extern "C" fn release(data: *mut c_void) {
            drop(Box::from_raw(data.cast::<Vec<u8>>()));
        }
        let bytes = Box::new(bytes);
        Self {
            data: bytes.as_ptr(),
            len: bytes.len(),
            private_data: Box::into_raw(bytes).cast(),
            release: Some(release),
        }
    }
    fn bytes(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.data, self.len) }
        }
    }
}

pub type Invoke = unsafe extern "C" fn(
    *mut c_void,
    u32,
    *const u8,
    usize,
    *const Handle,
    *mut FFI_ArrowSchema,
    *mut FFI_ArrowArray,
    *mut Response,
);

#[repr(C)]
pub struct Handle {
    abi_version: u32,
    struct_size: usize,
    data: *mut c_void,
    invoke: Option<Invoke>,
    retain: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
}
// The ABI requires thread-safe providers. Construction from foreign pointers is unsafe.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Default for Handle {
    fn default() -> Self {
        Self {
            abi_version: ABI_VERSION,
            struct_size: std::mem::size_of::<Self>(),
            data: ptr::null_mut(),
            invoke: None,
            retain: None,
            release: None,
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.data.is_null() {
            if let Some(release) = self.release.take() {
                unsafe { release(self.data) };
            }
        }
    }
}
impl Handle {
    fn validate(&self) -> Result<()> {
        if self.abi_version != ABI_VERSION
            || self.struct_size != std::mem::size_of::<Self>()
            || self.data.is_null()
            || self.invoke.is_none()
            || self.retain.is_none()
            || self.release.is_none()
        {
            return Err(invalid("invalid or incompatible data handle"));
        }
        Ok(())
    }
    /// Retain a borrowed C handle.
    ///
    /// # Safety
    /// Callbacks and data must remain valid through release. Providers must honor
    /// the ownership, thread-safety and operation contracts of this ABI.
    pub unsafe fn retain_foreign(&self) -> Result<Self> {
        self.validate()?;
        let data = self.retain.unwrap()(self.data);
        if data.is_null() {
            return Err(invalid("provider returned a null retained handle"));
        }
        Ok(Self {
            abi_version: self.abi_version,
            struct_size: self.struct_size,
            data,
            invoke: self.invoke,
            retain: self.retain,
            release: self.release,
        })
    }
    fn call(
        &self,
        op: u32,
        args: Value,
        child: Option<&Handle>,
        mut schema: Option<FFI_ArrowSchema>,
        mut array: Option<FFI_ArrowArray>,
    ) -> Result<Response> {
        self.validate()?;
        let args = serde_json::to_vec(&args)?;
        let mut response = Response::default();
        unsafe {
            self.invoke.unwrap()(
                self.data,
                op,
                args.as_ptr(),
                args.len(),
                child.map_or(ptr::null(), |h| h),
                schema.as_mut().map_or(ptr::null_mut(), |s| s),
                array.as_mut().map_or(ptr::null_mut(), |a| a),
                &mut response,
            );
        }
        if response.error_kind != 0 {
            return Err(OperationError::Detailed {
                kind: error_kind(response.error_kind),
                message: String::from_utf8_lossy(response.payload.bytes()).into_owned(),
                retry_safe: response.retry_safe != 0,
            }
            .into());
        }
        Ok(response)
    }
    fn json(&self, op: u32, args: Value) -> Result<Value> {
        self.call(op, args, None, None, None)?.json()
    }
}

#[repr(C)]
pub struct Response {
    error_kind: i32,
    retry_safe: u8,
    payload: Buffer,
    handle: Handle,
    schema: FFI_ArrowSchema,
    stream: FFI_ArrowArrayStream,
}
// ABI responses own their resources; provider release callbacks must support transfer
// to another thread, as required for thread-safe registry handles.
unsafe impl Send for Response {}
impl Default for Response {
    fn default() -> Self {
        Self {
            error_kind: 0,
            retry_safe: 0,
            payload: Buffer::default(),
            handle: Handle::default(),
            schema: FFI_ArrowSchema::empty(),
            stream: FFI_ArrowArrayStream::empty(),
        }
    }
}
impl Response {
    fn json(&self) -> Result<Value> {
        Ok(serde_json::from_slice(self.payload.bytes())?)
    }
    fn value(value: Value) -> Result<Self> {
        Ok(Self {
            payload: Buffer::new(serde_json::to_vec(&value)?),
            ..Self::default()
        })
    }
    fn error(error: crate::InterchangeError) -> Self {
        use crate::InterchangeError::*;
        let (kind, retry_safe) = match &error {
            Operation(e) => (e.kind(), e.retry_safe()),
            FileSystem(e) => (e.kind(), false),
            FacetNotSupported { .. }
            | CodecNotRegistered(_)
            | CodecWriterNotSupported(_)
            | UnsupportedPolicy(_) => (ErrorKind::NotSupported, false),
            StreamCancelled => (ErrorKind::Cancelled, false),
            StreamDeadlineExceeded => (ErrorKind::Timeout, false),
            _ => (ErrorKind::Invalid, false),
        };
        Self {
            error_kind: kind as i32,
            retry_safe: retry_safe.into(),
            payload: Buffer::new(error.to_string().into_bytes()),
            ..Self::default()
        }
    }
}
fn error_kind(kind: i32) -> ErrorKind {
    use ErrorKind::*;
    match kind {
        1 => NotFound,
        2 => PermissionDenied,
        3 => AlreadyExists,
        4 => NotADirectory,
        5 => IsADirectory,
        6 => Io,
        7 => Invalid,
        8 => NotSupported,
        10 => Conflict,
        11 => Gap,
        12 => Unavailable,
        13 => Timeout,
        14 => Corrupt,
        15 => Cancelled,
        16 => UnknownOutcome,
        _ => Other,
    }
}
fn invalid(message: impl Into<String>) -> crate::InterchangeError {
    fsspec_rs::FsError::InvalidArgument(message.into()).into()
}
fn operation_error(error: crate::InterchangeError) -> OperationError {
    match error {
        crate::InterchangeError::Operation(error) => error,
        crate::InterchangeError::FileSystem(error) => error.into(),
        error => OperationError::Detailed {
            kind: ErrorKind::Other,
            message: error.to_string(),
            retry_safe: false,
        },
    }
}

static SHARED: OnceLock<Handle> = OnceLock::new();
/// Install a retained shared registry in this copy of the Rust crate. Install
/// before registering factories; local entries are not implicitly migrated.
///
/// # Safety
/// `registry` must satisfy [`Handle::retain_foreign`] and refer to a registry.
pub unsafe fn install_shared_registry(registry: &Handle) -> Result<()> {
    let owned = registry.retain_foreign()?;
    owned.json(operation::SOURCES, json!({}))?;
    owned.json(operation::SINKS, json!({}))?;
    SHARED
        .set(owned)
        .map_err(|_| invalid("shared data registry is already installed"))
}
/// Export this module's process-default registries as a newly owned C handle.
pub fn export_registry() -> Handle {
    dispatch::export(dispatch::Object::Registry)
}

pub(crate) fn shared_open_source(url: &str, options: &FsOptions) -> Option<Result<OpenedSource>> {
    SHARED
        .get()
        .map(|r| adapters::open_source(r, operation::OPEN_SOURCE, url, options))
}
pub(crate) fn shared_open_sink(url: &str, options: &FsOptions) -> Option<Result<RegisteredSink>> {
    SHARED
        .get()
        .map(|r| adapters::open_sink(r, operation::OPEN_SINK, url, options))
}
/// Recover a factory implemented in this module without converting host-specific arguments.
pub fn local_source_factory(protocol: &str) -> Result<Option<Arc<dyn DataSourceFactory>>> {
    let Some(registry) = SHARED.get() else {
        return crate::DEFAULT_SOURCES.factory(protocol);
    };
    let response = registry.call(
        operation::GET_FACTORY,
        json!(["source", protocol]),
        None,
        None,
        None,
    )?;
    Ok(match dispatch::local(&response.handle) {
        Some(dispatch::Object::SourceFactory(factory)) => Some(factory.clone()),
        _ => None,
    })
}

/// Recover a locally implemented sink, if it is still the registered factory.
pub fn local_sink_factory(protocol: &str) -> Result<Option<Arc<dyn DataSinkFactory>>> {
    let Some(registry) = SHARED.get() else {
        return crate::DEFAULT_SINKS.factory(protocol);
    };
    let response = registry.call(
        operation::GET_FACTORY,
        json!(["sink", protocol]),
        None,
        None,
        None,
    )?;
    Ok(match dispatch::local(&response.handle) {
        Some(dispatch::Object::SinkFactory(factory)) => Some(factory.clone()),
        _ => None,
    })
}

pub(crate) fn shared_register_source(
    protocol: &str,
    factory: Arc<dyn DataSourceFactory>,
    replace: bool,
) -> Option<Result<()>> {
    SHARED.get().map(|r| {
        let args =
            discovery::factory_registration(protocol, replace, factory.storage_options_schema());
        r.call(
            operation::REGISTER_SOURCE,
            args,
            Some(&dispatch::export(dispatch::Object::SourceFactory(factory))),
            None,
            None,
        )
        .map(|_| ())
    })
}
pub(crate) fn shared_register_sink(
    protocol: &str,
    factory: Arc<dyn DataSinkFactory>,
    replace: bool,
) -> Option<Result<()>> {
    SHARED.get().map(|r| {
        let args =
            discovery::factory_registration(protocol, replace, factory.storage_options_schema());
        r.call(
            operation::REGISTER_SINK,
            args,
            Some(&dispatch::export(dispatch::Object::SinkFactory(factory))),
            None,
            None,
        )
        .map(|_| ())
    })
}

pub(crate) fn shared_register_codec(
    codec: Arc<dyn crate::Codec>,
    replace: bool,
) -> Option<Result<()>> {
    SHARED.get().map(|r| {
        r.call(
            operation::REGISTER_CODEC,
            json!({"replace":replace}),
            Some(&dispatch::export(dispatch::Object::Codec(codec))),
            None,
            None,
        )
        .map(|_| ())
    })
}
pub(crate) fn shared_get_codec(name: &str) -> Option<Result<Arc<dyn crate::Codec>>> {
    SHARED.get().map(|r| {
        let response = r.call(operation::GET_CODEC, json!({"name":name}), None, None, None)?;
        Ok(Arc::new(codecs::ForeignCodec::new(response.handle)?) as Arc<dyn crate::Codec>)
    })
}
pub(crate) fn shared_codec_descriptors() -> Option<Result<Vec<crate::CodecDescriptor>>> {
    SHARED.get().map(|r| {
        Ok(serde_json::from_value(
            r.json(operation::CODECS, json!({}))?,
        )?)
    })
}
pub(crate) fn shared_codec_from_path(path: &str) -> Option<Result<Option<crate::DataFormat>>> {
    SHARED.get().map(|r| {
        let name: Option<String> =
            serde_json::from_value(r.json(operation::CODEC_FROM_PATH, json!({"path":path}))?)?;
        name.map(|n| crate::DataFormat::new(&n)).transpose()
    })
}

pub(crate) fn shared_register_schema_format(
    format: &crate::SchemaFormat,
    decoder: crate::SchemaDecoder,
    replace: bool,
) -> Option<Result<()>> {
    SHARED.get().map(|r| {
        r.call(
            operation::REGISTER_SCHEMA_FORMAT,
            json!({"name":format.as_str(),"replace":replace}),
            Some(&dispatch::export(dispatch::Object::SchemaDecoder(decoder))),
            None,
            None,
        )
        .map(|_| ())
    })
}
pub(crate) fn shared_register_schema_provider(
    name: &str,
    provider: Arc<dyn crate::SchemaProvider>,
    replace: bool,
    builtin: bool,
) -> Option<Result<()>> {
    SHARED.get().map(|r| {
        r.call(
            operation::REGISTER_SCHEMA_PROVIDER,
            json!({"name":name,"replace":replace, "builtin":builtin}),
            Some(&dispatch::export(dispatch::Object::SchemaProvider(
                provider,
            ))),
            None,
            None,
        )
        .map(|_| ())
    })
}
pub(crate) fn shared_schema_decoder(
    format: &crate::SchemaFormat,
) -> Option<Result<crate::SchemaDecoder>> {
    SHARED.get().map(|r| {
        extensions::foreign_decoder(
            r.call(
                operation::GET_SCHEMA_FORMAT,
                json!({"name":format.as_str()}),
                None,
                None,
                None,
            )?
            .handle,
        )
    })
}
pub(crate) fn shared_schema_provider(
    name: &str,
) -> Option<Result<Option<Arc<dyn crate::SchemaProvider>>>> {
    SHARED.get().map(|r| {
        let response = r.call(
            operation::GET_SCHEMA_PROVIDER,
            json!({"name":name}),
            None,
            None,
            None,
        )?;
        if response.json()?.as_bool() == Some(false) {
            return Ok(None);
        }
        response.handle.validate()?;
        if let Some(dispatch::Object::SchemaProvider(provider)) = dispatch::local(&response.handle)
        {
            return Ok(Some(provider.clone()));
        }
        Ok(Some(Arc::new(extensions::ForeignProvider(response.handle))
            as Arc<dyn crate::SchemaProvider>))
    })
}
pub(crate) fn shared_schema_names(providers: bool) -> Option<Result<Vec<String>>> {
    SHARED.get().map(|r| {
        Ok(serde_json::from_value(r.json(
            if providers {
                operation::SCHEMA_PROVIDERS
            } else {
                operation::SCHEMA_FORMATS
            },
            json!({}),
        )?)?)
    })
}
pub(crate) fn shared_register_converter(
    converter: Arc<dyn crate::Converter>,
    replace: bool,
    builtin: bool,
) -> Option<Result<()>> {
    SHARED.get().map(|r| r.call(operation::REGISTER_CONVERTER, json!({"source":converter.source_type(),"target":converter.target_type(),"replace":replace, "builtin":builtin}), Some(&dispatch::export(dispatch::Object::Converter(converter.clone()))),None,None).map(|_| ()))
}
pub(crate) fn shared_converter(
    source: &str,
    target: &str,
) -> Option<Result<Arc<dyn crate::Converter>>> {
    SHARED.get().map(|r| {
        let response = r.call(
            operation::GET_CONVERTER,
            json!({"source":source,"target":target}),
            None,
            None,
            None,
        )?;
        response.handle.validate()?;
        if let Some(dispatch::Object::Converter(converter)) = dispatch::local(&response.handle) {
            return Ok(converter.clone());
        }
        Ok(Arc::new(extensions::ForeignConverter {
            handle: response.handle,
            source_type: source.into(),
            target_type: target.into(),
        }) as Arc<dyn crate::Converter>)
    })
}
pub(crate) fn shared_converter_routes() -> Option<Result<Vec<(String, String)>>> {
    SHARED.get().map(|r| {
        Ok(serde_json::from_value(
            r.json(operation::CONVERTERS, json!({}))?,
        )?)
    })
}

pub(crate) fn shared_register_renderer(
    facet: &str,
    name: &str,
    renderer: Arc<dyn crate::ViewRenderer>,
    replace: bool,
) -> Option<Result<()>> {
    SHARED.get().map(|r| {
        r.call(
            operation::REGISTER_VIEW_RENDERER,
            json!({"facet":facet,"name":name,"replace":replace}),
            Some(&dispatch::export(dispatch::Object::ViewRenderer(renderer))),
            None,
            None,
        )
        .map(|_| ())
    })
}
pub(crate) fn shared_renderer(
    facet: &str,
    name: &str,
) -> Option<Result<Option<Arc<dyn crate::ViewRenderer>>>> {
    SHARED.get().map(|r| {
        let response = r.call(
            operation::GET_VIEW_RENDERER,
            json!({"facet":facet,"name":name}),
            None,
            None,
            None,
        )?;
        if response.json()? == json!(false) {
            return Ok(None);
        }
        response.handle.validate()?;
        Ok(Some(
            Arc::new(renderers::ForeignRenderer(response.handle)) as Arc<dyn crate::ViewRenderer>
        ))
    })
}
pub(crate) fn shared_renderer_names() -> Option<Result<Vec<(String, String)>>> {
    SHARED.get().map(|r| {
        Ok(serde_json::from_value(
            r.json(operation::VIEW_RENDERERS, json!({}))?,
        )?)
    })
}
