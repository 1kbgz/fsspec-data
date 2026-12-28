//! URL factories for data sources and configured table sinks.
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock, RwLock},
};

use fsspec_rs::{url_to_fs, FsError, FsOptions};

use crate::{DataSource, FileDataSource, Result};

/// A source and the path inside its namespace selected by a URL.
pub type OpenedSource = (Arc<dyn DataSource>, String);

pub trait DataSourceFactory: Send + Sync + std::any::Any {
    /// Resolve the complete URL without discarding authority or connection options.
    fn open(&self, url: &str, options: &FsOptions) -> Result<OpenedSource>;

    /// JSON Schema for connection options before conversion to string-valued `FsOptions`.
    fn storage_options_schema(&self) -> Option<&str> {
        None
    }
}

impl<F> DataSourceFactory for F
where
    F: Fn(&str, &FsOptions) -> Result<OpenedSource> + Send + Sync + 'static,
{
    fn open(&self, url: &str, options: &FsOptions) -> Result<OpenedSource> {
        self(url, options)
    }
}

/// An independent registry. Factories run without a registry lock and instances
/// are not cached, so connection options cannot leak between callers.
#[derive(Default)]
pub struct DataSourceRegistry {
    factories: RwLock<BTreeMap<String, Arc<dyn DataSourceFactory>>>,
    discover: RwLock<Option<Arc<Discovery>>>,
}

pub type Discovery = dyn Fn(&str) -> Result<()> + Send + Sync;

impl DataSourceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install lazy provider discovery. Called only for an unregistered protocol,
    /// outside registry locks; discovery failures propagate to the caller.
    pub fn set_discovery(&self, discover: Arc<Discovery>) {
        let previous = self
            .discover
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .replace(discover);
        drop(previous);
    }

    pub fn register<F: DataSourceFactory + 'static>(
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
        factory: Arc<dyn DataSourceFactory>,
        replace: bool,
    ) -> Result<()> {
        let protocol = normalize_protocol(protocol)?;
        let previous = {
            let mut factories = self.factories.write().unwrap_or_else(|e| e.into_inner());
            if factories.contains_key(&protocol) && !replace {
                return Err(FsError::InvalidArgument(format!(
                    "data source protocol {protocol:?} is already registered"
                ))
                .into());
            }
            factories.insert(protocol, factory)
        };
        // A provider destructor may itself use the registry.
        drop(previous);
        Ok(())
    }

    /// Return the currently registered factory without invoking discovery.
    pub fn factory(&self, protocol: &str) -> Result<Option<Arc<dyn DataSourceFactory>>> {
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

    pub fn open(&self, url: &str, options: &FsOptions) -> Result<OpenedSource> {
        open_resolved(self.resolve_factory(url)?, url, options)
    }

    /// Inspect the selected source factory, including lazy registrations.
    pub fn storage_options_schema(&self, protocol: &str) -> Result<Option<String>> {
        Ok(self
            .discover_factory(protocol)?
            .and_then(|factory| factory.storage_options_schema().map(str::to_owned)))
    }

    pub(crate) fn resolve_factory(&self, url: &str) -> Result<Option<Arc<dyn DataSourceFactory>>> {
        self.discover_factory(&protocol_from_url(url)?)
    }

    fn discover_factory(&self, protocol: &str) -> Result<Option<Arc<dyn DataSourceFactory>>> {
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
pub(crate) fn open_resolved(
    factory: Option<Arc<dyn DataSourceFactory>>,
    url: &str,
    options: &FsOptions,
) -> Result<OpenedSource> {
    match factory {
        Some(factory) => factory.open(url, options),
        None => {
            let (fs, path) = url_to_fs(url, options)?;
            Ok((Arc::new(FileDataSource::new(fs)), path))
        }
    }
}

pub static DEFAULT_SOURCES: LazyLock<DataSourceRegistry> = LazyLock::new(DataSourceRegistry::new);

pub fn register_source<F: DataSourceFactory + 'static>(
    protocol: &str,
    factory: F,
    replace: bool,
) -> Result<()> {
    let factory: Arc<dyn DataSourceFactory> = Arc::new(factory);
    match crate::registry_abi::shared_register_source(protocol, factory.clone(), replace) {
        Some(result) => result,
        None => DEFAULT_SOURCES.register_shared(protocol, factory, replace),
    }
}

pub fn open_source(url: &str, options: &FsOptions) -> Result<OpenedSource> {
    crate::registry_abi::shared_open_source(url, options)
        .unwrap_or_else(|| DEFAULT_SOURCES.open(url, options))
}

pub(crate) fn normalize_protocol(protocol: &str) -> Result<String> {
    let protocol = protocol.trim().to_ascii_lowercase();
    let mut bytes = protocol.bytes();
    if !bytes.next().is_some_and(|c| c.is_ascii_alphabetic())
        || !bytes.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'.' | b'-'))
    {
        return Err(FsError::InvalidArgument("invalid data protocol".into()).into());
    }
    Ok(protocol)
}

pub(crate) fn protocol_from_url(url: &str) -> Result<String> {
    if url.contains("::") {
        return Err(FsError::NotSupported("chained data URLs are not supported".into()).into());
    }
    normalize_protocol(
        url.split_once("://")
            .map_or("file", |(protocol, _)| protocol),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Facet, Node};

    struct Source(String);
    impl DataSource for Source {
        fn describe(&self, path: &str) -> Result<Node> {
            Ok(Node::new(format!("{}/{path}", self.0), [Facet::Children]))
        }
    }

    #[test]
    fn normalize_replace_and_preserve_options() -> Result<()> {
        let registry = DataSourceRegistry::new();
        registry.register(
            " TEST+DB ",
            |url: &str, options: &FsOptions| {
                Ok((
                    Arc::new(Source(options["scope"].clone())) as Arc<dyn DataSource>,
                    url.into(),
                ))
            },
            false,
        )?;
        assert_eq!(registry.protocols(), vec!["test+db"]);
        let first = registry.open(
            "TEST+DB://host/table",
            &[("scope".into(), "first".into())].into(),
        )?;
        let second = registry.open(
            "test+db://host/table",
            &[("scope".into(), "second".into())].into(),
        )?;
        assert_eq!(first.1, "TEST+DB://host/table");
        assert_eq!(first.0.describe("x")?.path, "first/x");
        assert_eq!(second.0.describe("x")?.path, "second/x");
        let fail = |_: &str, _: &FsOptions| -> Result<OpenedSource> {
            Err(FsError::PermissionDenied("provider refused".into()).into())
        };
        assert!(registry.register("test+db", fail, false).is_err());
        registry.register("test+db", fail, true)?;
        assert!(registry
            .open("test+db://x", &FsOptions::new())
            .err()
            .unwrap()
            .to_string()
            .contains("provider refused"));
        Ok(())
    }

    #[test]
    fn factories_can_register_and_local_files_fall_back() -> Result<()> {
        let registry = Arc::new(DataSourceRegistry::new());
        let weak = Arc::downgrade(&registry);
        registry.register(
            "outer",
            move |_: &str, _: &FsOptions| {
                let registry = weak.upgrade().unwrap();
                registry.register(
                    "inner",
                    |_: &str, _: &FsOptions| {
                        Ok((
                            Arc::new(Source("inner".into())) as Arc<dyn DataSource>,
                            String::new(),
                        ))
                    },
                    false,
                )?;
                registry.open("inner://", &FsOptions::new())
            },
            false,
        )?;
        assert_eq!(
            registry
                .open("outer://", &FsOptions::new())?
                .0
                .describe("x")?
                .path,
            "inner/x"
        );
        let (source, path) = registry.open(env!("CARGO_MANIFEST_DIR"), &FsOptions::new())?;
        assert!(source.describe(&path)?.has(Facet::Children));
        assert!(registry.open("zip::file://x", &FsOptions::new()).is_err());
        assert!(registry
            .register("bad/name", |_: &str, _: &FsOptions| unreachable!(), false)
            .is_err());
        Ok(())
    }
}
