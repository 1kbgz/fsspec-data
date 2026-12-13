//! Named codecs shared by interchange, sources and views.
use crate::source_registry::Discovery;
use crate::{Codec, CodecCapabilities, DataFormat, InterchangeError, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock, RwLock},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecDescriptor {
    pub name: String,
    /// Suffixes omit the leading dot; compound suffixes are supported.
    pub suffixes: Vec<String>,
    pub media_type: String,
    pub capabilities: CodecCapabilities,
}
impl CodecDescriptor {
    pub fn for_codec(format: DataFormat, capabilities: CodecCapabilities) -> Self {
        let (suffixes, media_type) = match format.as_str() {
            "arrow" => (vec!["arrow", "ipc"], "application/vnd.apache.arrow.stream"),
            "parquet" => (vec!["parquet", "pq"], "application/vnd.apache.parquet"),
            "csv" => (vec!["csv"], "text/csv"),
            "jsonl" => (vec!["jsonl", "ndjson"], "application/x-ndjson"),
            "avro" => (vec!["avro"], "application/avro"),
            name => (vec![name], "application/octet-stream"),
        };
        Self {
            name: format.as_str().into(),
            suffixes: suffixes.into_iter().map(Into::into).collect(),
            media_type: media_type.into(),
            capabilities,
        }
    }
    pub(crate) fn validate(&mut self) -> Result<()> {
        self.name = DataFormat::new(&self.name)?.as_str().into();
        for suffix in &mut self.suffixes {
            *suffix = suffix.to_ascii_lowercase();
            if suffix.is_empty()
                || suffix.starts_with('.')
                || suffix.ends_with('.')
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
            {
                return Err(invalid("invalid codec suffix"));
            }
        }
        self.suffixes.sort();
        self.suffixes.dedup();
        Ok(())
    }
}
#[derive(Clone)]
struct Entry {
    descriptor: CodecDescriptor,
    codec: Arc<dyn Codec>,
}
#[derive(Default)]
pub struct CodecRegistry {
    entries: RwLock<BTreeMap<String, Entry>>,
    builtins: BTreeMap<String, Entry>,
    discover: RwLock<Option<Arc<Discovery>>>,
    shared: bool,
}
impl CodecRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_builtins() -> Self {
        let registry = Self::new();
        for codec in [
            Arc::new(crate::ArrowIpcCodec) as Arc<dyn Codec>,
            Arc::new(crate::ParquetCodec),
            Arc::new(crate::CsvCodec),
            Arc::new(crate::JsonLinesCodec),
            Arc::new(crate::AvroCodec),
        ] {
            registry
                .register_shared(codec, false)
                .expect("valid built-in codec");
        }
        for (name, options) in [
            ("tsv", serde_json::json!({"delimiter":"\t"})),
            ("csv.gz", serde_json::json!({"compression":"gzip"})),
            (
                "tsv.gz",
                serde_json::json!({"delimiter":"\t","compression":"gzip"}),
            ),
        ] {
            registry
                .register_encoding(
                    name,
                    &crate::Encoding::new(
                        "csv",
                        serde_json::from_value(options).expect("valid CSV options"),
                    )
                    .expect("valid encoding"),
                    vec![name.into()],
                    false,
                )
                .expect("valid built-in encoding");
        }
        Self {
            builtins: registry
                .entries
                .into_inner()
                .unwrap_or_else(|e| e.into_inner()),
            ..Self::new()
        }
    }
    pub fn set_discovery(&self, discover: Arc<Discovery>) {
        let previous = self
            .discover
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .replace(discover);
        drop(previous);
    }
    fn discover(&self, name: &str) -> Result<()> {
        let discover = self
            .discover
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(discover) = discover {
            discover(name)?;
        }
        Ok(())
    }
    /// Register a configured codec snapshot under a name and filename suffixes.
    pub fn register_encoding(
        &self,
        name: &str,
        encoding: &crate::Encoding,
        suffixes: Vec<String>,
        replace: bool,
    ) -> Result<()> {
        let codec = encoding.codec(self)?;
        self.register(
            crate::encoding::NamedEncoding::new(name, suffixes, codec)?,
            replace,
        )
    }
    /// Remove the matched registered suffix, including compound suffixes.
    pub fn split_path(&self, path: &str) -> Result<Option<(String, DataFormat)>> {
        let Some(format) = self.from_path(path)? else {
            return Ok(None);
        };
        let descriptor = self.get(&format)?.descriptor();
        let lower = path.to_ascii_lowercase();
        let suffix = descriptor
            .suffixes
            .iter()
            .filter(|s| lower.ends_with(&format!(".{s}")))
            .max_by_key(|s| s.len())
            .ok_or_else(|| invalid("codec suffix changed during lookup"))?;
        Ok(Some((path[..path.len() - suffix.len() - 1].into(), format)))
    }
    pub fn register<C: Codec + 'static>(&self, codec: C, replace: bool) -> Result<()> {
        self.register_shared(Arc::new(codec), replace)
    }
    pub fn register_shared(&self, codec: Arc<dyn Codec>, replace: bool) -> Result<()> {
        let mut descriptor = codec.descriptor();
        descriptor.validate()?;
        if DataFormat::new(codec.format().as_str())?.as_str() != descriptor.name
            || codec.capabilities() != descriptor.capabilities
        {
            return Err(invalid("codec descriptor differs from implementation"));
        }
        if self.shared {
            if let Some(result) = crate::registry_abi::shared_register_codec(codec.clone(), replace)
            {
                return result;
            }
        }
        let previous = {
            let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
            if entries.contains_key(&descriptor.name) && !replace {
                return Err(invalid("codec is already registered"));
            }
            if entries.values().any(|e| {
                e.descriptor.name != descriptor.name
                    && e.descriptor
                        .suffixes
                        .iter()
                        .any(|s| descriptor.suffixes.contains(s))
            }) {
                return Err(invalid("codec suffix is already registered"));
            }
            entries.insert(descriptor.name.clone(), Entry { descriptor, codec })
        };
        drop(previous);
        Ok(())
    }
    /// Explicit entries only, without discovery or built-in fallback.
    pub fn registered(&self, name: &str) -> Result<Option<Arc<dyn Codec>>> {
        let name = DataFormat::new(name)?;
        Ok(self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name.as_str())
            .map(|e| e.codec.clone()))
    }
    pub fn is_builtin(&self, name: impl AsRef<str>) -> Result<bool> {
        let codec = self.get(name)?;
        Ok(codec.is_builtin())
    }
    pub fn get_with_options(
        &self,
        name: impl AsRef<str>,
        options: &crate::CodecOptions,
    ) -> Result<Arc<dyn Codec>> {
        let codec = self.get(name)?;
        if options.is_empty() {
            Ok(codec)
        } else {
            codec.configure(options)
        }
    }
    pub fn get(&self, name: impl AsRef<str>) -> Result<Arc<dyn Codec>> {
        let name = DataFormat::new(name.as_ref())?;
        if self.shared {
            if let Some(result) = crate::registry_abi::shared_get_codec(name.as_str()) {
                let codec = result?;
                // Keep native range reads and row selection for built-ins.
                // Always ask the host first so explicit replacements win.
                if codec.is_builtin() {
                    if let Some(entry) = self.builtins.get(name.as_str()) {
                        return Ok(entry.codec.clone());
                    }
                }
                return Ok(codec);
            }
        }
        self.get_local(name.as_str())
    }
    pub(crate) fn get_local(&self, name: &str) -> Result<Arc<dyn Codec>> {
        if let Some(codec) = self.registered(name)? {
            return Ok(codec);
        }
        self.discover(name)?;
        if let Some(codec) = self.registered(name)? {
            return Ok(codec);
        }
        self.builtins
            .get(name)
            .map(|e| e.codec.clone())
            .ok_or_else(|| InterchangeError::CodecNotRegistered(name.into()))
    }
    /// Lists installed codecs without importing entry points.
    pub fn descriptors(&self) -> Result<Vec<CodecDescriptor>> {
        if self.shared {
            if let Some(result) = crate::registry_abi::shared_codec_descriptors() {
                return result;
            }
        }
        let mut entries = self.builtins.clone();
        entries.extend(
            self.entries
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        );
        Ok(entries.into_values().map(|e| e.descriptor).collect())
    }
    pub fn from_path(&self, path: &str) -> Result<Option<DataFormat>> {
        if self.shared {
            if let Some(result) = crate::registry_abi::shared_codec_from_path(path) {
                return result;
            }
        }
        self.discover("*")?;
        let path = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
        // Longer compound suffixes win. Explicit registrations override built-in suffixes.
        let descriptors = self.descriptors()?;
        let entries = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let best = descriptors
            .iter()
            .flat_map(|d| d.suffixes.iter().map(move |s| (d, s)))
            .filter(|(_, s)| path.ends_with(&format!(".{s}")))
            .max_by_key(|(d, s)| (s.len(), entries.contains_key(&d.name)));
        best.map(|(d, _)| DataFormat::new(&d.name)).transpose()
    }
}
fn invalid(message: &str) -> InterchangeError {
    fsspec_rs::FsError::InvalidArgument(message.into()).into()
}
pub static DEFAULT_REGISTRY: LazyLock<CodecRegistry> = LazyLock::new(|| CodecRegistry {
    shared: true,
    ..CodecRegistry::with_builtins()
});
pub fn register_codec<C: Codec + 'static>(codec: C, replace: bool) -> Result<()> {
    DEFAULT_REGISTRY.register(codec, replace)
}
