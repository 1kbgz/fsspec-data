//! URL lookup for sinks whose options and receipts cross a dynamic boundary.
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock, RwLock},
};

use arrow::{array::RecordBatch, datatypes::SchemaRef};
use fsspec_rs::{ErrorKind, FsError, FsOptions, OperationError};
use serde::Serialize;
use serde_json::Value;

use crate::{
    sink::{DataSink, DataWriter, RecoveryAction, WriteMode},
    source_registry::{normalize_protocol, protocol_from_url},
    Result,
};

type WriteResult<T> = std::result::Result<T, OperationError>;
type Writer = dyn DataWriter<
    BatchReceipt = Value,
    PublicationReceipt = Value,
    RecoveryToken = WriteResult<Value>,
>;
type Sink = dyn DataSink<Options = Value, Writer = RegisteredWriter>;

/// A dynamic writer. Receipt documents retain backend field names. Token
/// serialization is fallible; typed backend writers keep their original token type.
pub struct RegisteredWriter(Box<Writer>);

impl RegisteredWriter {
    pub fn from_erased(writer: Box<Writer>) -> Self {
        Self(writer)
    }
    pub fn new<W>(writer: W) -> Self
    where
        W: DataWriter + 'static,
        W::BatchReceipt: Serialize,
        W::PublicationReceipt: Serialize,
        W::RecoveryToken: Serialize,
    {
        Self(Box::new(JsonWriter(writer)))
    }
}

impl DataWriter for RegisteredWriter {
    type BatchReceipt = Value;
    type PublicationReceipt = Value;
    type RecoveryToken = WriteResult<Value>;
    fn schema(&self) -> SchemaRef {
        self.0.schema()
    }
    fn progress_unit(&self) -> &str {
        self.0.progress_unit()
    }
    fn position(&self) -> u64 {
        self.0.position()
    }
    fn recovery_token(&self) -> Self::RecoveryToken {
        self.0.recovery_token()
    }
    fn resolve(&mut self, action: RecoveryAction) -> WriteResult<Value> {
        self.0.resolve(action)
    }
    fn write_batch(&mut self, position: u64, key: &str, batch: &RecordBatch) -> WriteResult<Value> {
        self.0.write_batch(position, key, batch)
    }
    fn flush(&mut self) -> WriteResult<()> {
        self.0.flush()
    }
    fn commit(&mut self) -> WriteResult<Value> {
        self.0.commit()
    }
    fn finish(&mut self) -> WriteResult<Value> {
        self.0.finish()
    }
    fn abort(&mut self) -> WriteResult<()> {
        self.0.abort()
    }
    fn close(&mut self) -> WriteResult<()> {
        self.0.close()
    }
}

struct JsonWriter<W>(W);
fn document<T: Serialize>(value: T) -> WriteResult<Value> {
    serde_json::to_value(value).map_err(|e| OperationError::Detailed {
        kind: ErrorKind::Invalid,
        message: format!("cannot serialize writer receipt: {e}"),
        // Publication may have succeeded before receipt serialization failed.
        retry_safe: false,
    })
}
impl<W> DataWriter for JsonWriter<W>
where
    W: DataWriter,
    W::BatchReceipt: Serialize,
    W::PublicationReceipt: Serialize,
    W::RecoveryToken: Serialize,
{
    type BatchReceipt = Value;
    type PublicationReceipt = Value;
    type RecoveryToken = WriteResult<Value>;
    fn schema(&self) -> SchemaRef {
        self.0.schema()
    }
    fn progress_unit(&self) -> &str {
        self.0.progress_unit()
    }
    fn position(&self) -> u64 {
        self.0.position()
    }
    fn recovery_token(&self) -> Self::RecoveryToken {
        document(self.0.recovery_token())
    }
    fn resolve(&mut self, action: RecoveryAction) -> WriteResult<Value> {
        document(self.0.resolve(action)?)
    }
    fn write_batch(&mut self, position: u64, key: &str, batch: &RecordBatch) -> WriteResult<Value> {
        document(self.0.write_batch(position, key, batch)?)
    }
    fn flush(&mut self) -> WriteResult<()> {
        self.0.flush()
    }
    fn commit(&mut self) -> WriteResult<Value> {
        document(self.0.commit()?)
    }
    fn finish(&mut self) -> WriteResult<Value> {
        document(self.0.finish()?)
    }
    fn abort(&mut self) -> WriteResult<()> {
        self.0.abort()
    }
    fn close(&mut self) -> WriteResult<()> {
        self.0.close()
    }
}

/// A configured sink with JSON options, intended for URL factories and the C ABI.
/// Existing backend APIs remain typed. Each adapter validates its own options.
#[derive(Clone)]
pub struct RegisteredSink(Arc<Sink>);

impl RegisteredSink {
    pub fn from_erased(sink: Arc<Sink>) -> Self {
        Self(sink)
    }
    pub fn new<S, F>(sink: S, parse_options: F) -> Self
    where
        S: DataSink + 'static,
        S::Writer: 'static,
        <S::Writer as DataWriter>::BatchReceipt: Serialize,
        <S::Writer as DataWriter>::PublicationReceipt: Serialize,
        <S::Writer as DataWriter>::RecoveryToken: Serialize,
        F: Fn(Value) -> WriteResult<S::Options> + Send + Sync + 'static,
    {
        Self(Arc::new(JsonSink {
            sink,
            parse_options,
        }))
    }
}

impl DataSink for RegisteredSink {
    type Options = Value;
    type Writer = RegisteredWriter;
    fn open_writer(
        &self,
        schema: SchemaRef,
        mode: WriteMode,
        options: Value,
    ) -> WriteResult<RegisteredWriter> {
        self.0.open_writer(schema, mode, options)
    }
}

struct JsonSink<S, F> {
    sink: S,
    parse_options: F,
}
impl<S, F> DataSink for JsonSink<S, F>
where
    S: DataSink,
    S::Writer: 'static,
    <S::Writer as DataWriter>::BatchReceipt: Serialize,
    <S::Writer as DataWriter>::PublicationReceipt: Serialize,
    <S::Writer as DataWriter>::RecoveryToken: Serialize,
    F: Fn(Value) -> WriteResult<S::Options> + Send + Sync,
{
    type Options = Value;
    type Writer = RegisteredWriter;
    fn open_writer(
        &self,
        schema: SchemaRef,
        mode: WriteMode,
        options: Value,
    ) -> WriteResult<RegisteredWriter> {
        let options = (self.parse_options)(options)?;
        Ok(RegisteredWriter::new(
            self.sink.open_writer(schema, mode, options)?,
        ))
    }
}

pub trait DataSinkFactory: Send + Sync + std::any::Any {
    fn open(&self, url: &str, options: &FsOptions) -> Result<RegisteredSink>;

    /// JSON Schema for connection options, independent of writer options and data schema.
    fn storage_options_schema(&self) -> Option<&str> {
        None
    }
}
impl<F> DataSinkFactory for F
where
    F: Fn(&str, &FsOptions) -> Result<RegisteredSink> + Send + Sync + 'static,
{
    fn open(&self, url: &str, options: &FsOptions) -> Result<RegisteredSink> {
        self(url, options)
    }
}

/// Sink lookup has no filesystem fallback: accepting byte writes does not imply
/// support for positioned, idempotent table writes.
#[derive(Default)]
pub struct DataSinkRegistry {
    factories: RwLock<BTreeMap<String, Arc<dyn DataSinkFactory>>>,
    discover: RwLock<Option<Arc<crate::source_registry::Discovery>>>,
}
impl DataSinkRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_discovery(&self, discover: Arc<crate::source_registry::Discovery>) {
        let previous = self
            .discover
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .replace(discover);
        drop(previous);
    }
    pub fn register<F: DataSinkFactory + 'static>(
        &self,
        protocol: &str,
        factory: F,
        replace: bool,
    ) -> Result<()> {
        self.register_shared(protocol, Arc::new(factory), replace)
    }
    pub fn register_shared(
        &self,
        protocol: &str,
        factory: Arc<dyn DataSinkFactory>,
        replace: bool,
    ) -> Result<()> {
        let protocol = normalize_protocol(protocol)?;
        let previous = {
            let mut factories = self.factories.write().unwrap_or_else(|e| e.into_inner());
            if factories.contains_key(&protocol) && !replace {
                return Err(FsError::InvalidArgument(format!(
                    "data sink protocol {protocol:?} is already registered"
                ))
                .into());
            }
            factories.insert(protocol, factory)
        };
        drop(previous);
        Ok(())
    }
    /// Return the currently registered factory without invoking discovery.
    pub fn factory(&self, protocol: &str) -> Result<Option<Arc<dyn DataSinkFactory>>> {
        let protocol = normalize_protocol(protocol)?;
        Ok(self
            .factories
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&protocol)
            .cloned())
    }

    pub fn protocols(&self) -> Vec<String> {
        self.factories
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }
    pub fn open(&self, url: &str, options: &FsOptions) -> Result<RegisteredSink> {
        let protocol = protocol_from_url(url)?;
        let factory = self.discover_factory(&protocol)?.ok_or_else(|| {
            FsError::NotSupported(format!("no data sink registered for {protocol:?}"))
        })?;
        factory.open(url, options)
    }

    /// Inspect the selected sink factory, including lazy registrations.
    pub fn storage_options_schema(&self, protocol: &str) -> Result<Option<String>> {
        Ok(self
            .discover_factory(protocol)?
            .and_then(|factory| factory.storage_options_schema().map(str::to_owned)))
    }

    fn discover_factory(&self, protocol: &str) -> Result<Option<Arc<dyn DataSinkFactory>>> {
        let protocol = normalize_protocol(protocol)?;
        let mut factory = self.factory(&protocol)?;
        if factory.is_none() {
            let discover = self
                .discover
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(discover) = discover {
                discover(&protocol)?;
                factory = self.factory(&protocol)?;
            }
        }
        Ok(factory)
    }
}

pub static DEFAULT_SINKS: LazyLock<DataSinkRegistry> = LazyLock::new(DataSinkRegistry::new);
pub fn register_sink<F: DataSinkFactory + 'static>(
    protocol: &str,
    factory: F,
    replace: bool,
) -> Result<()> {
    let factory: Arc<dyn DataSinkFactory> = Arc::new(factory);
    match crate::registry_abi::shared_register_sink(protocol, factory.clone(), replace) {
        Some(result) => result,
        None => DEFAULT_SINKS.register_shared(protocol, factory, replace),
    }
}
pub fn open_sink(url: &str, options: &FsOptions) -> Result<RegisteredSink> {
    crate::registry_abi::shared_open_sink(url, options)
        .unwrap_or_else(|| DEFAULT_SINKS.open(url, options))
}
