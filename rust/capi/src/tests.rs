use super::*;
use core_data::{registry_abi as abi, *};
#[cfg(feature = "shared-fs")]
use fsspec as _;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

struct Connected;
impl DataSourceFactory for Connected {
    fn open(&self, _: &str, _: &BTreeMap<String, String>) -> Result<OpenedSource> {
        panic!("metadata lookup must not open a source")
    }
    fn storage_options_schema(&self) -> Option<&str> {
        Some(r#"{"title":"HostSource","type":"object"}"#)
    }
}
impl DataSinkFactory for Connected {
    fn open(&self, _: &str, _: &BTreeMap<String, String>) -> Result<RegisteredSink> {
        panic!("metadata lookup must not open a sink")
    }
    fn storage_options_schema(&self) -> Option<&str> {
        Some(r#"{"title":"HostSink","type":"object"}"#)
    }
}

struct Export(&'static str);
impl Converter for Export {
    fn source_type(&self) -> &str {
        "table"
    }
    fn target_type(&self) -> &str {
        self.0
    }
    fn convert(
        &self,
        _: &ConversionEndpoint,
        _: &ConversionEndpoint,
        _: &HashMap<String, String>,
    ) -> Result<()> {
        Ok(())
    }
}

// Installation is process-wide. Exercise the host before installation and
// then the linked consumer in the same test, with no other registry users.
#[test]
fn linked_registry_preserves_factories_and_discovers_fallbacks() -> Result<()> {
    let borrowed = fsspec_data_registry_v1();
    assert!(!borrowed.is_null());
    assert_eq!(fsspec_data_abi_version(), ABI_VERSION);
    drop(fsspec_data_sys::registry()?);
    assert_eq!(borrowed, fsspec_data_registry_v1());

    let source = |_: &str, _: &BTreeMap<String, String>| -> Result<OpenedSource> {
        panic!("lookup must not open a source")
    };
    let sink = |_: &str, _: &BTreeMap<String, String>| -> Result<RegisteredSink> {
        panic!("lookup must not open a sink")
    };
    register_source("original", source, false)?;
    register_sink("original", sink, false)?;
    register_source("connected", Connected, false)?;
    register_sink("connected", Connected, false)?;
    assert_eq!(abi::protocols("source")?, ["connected", "original"]);
    assert_eq!(abi::protocols("sink")?, ["connected", "original"]);
    assert!(abi::local_source_factory("original")?.is_some());
    assert!(abi::local_sink_factory("original")?.is_some());
    assert!(abi::protocols("unknown").is_err());

    let provider: Arc<dyn SchemaProvider> =
        Arc::new(|_: &SchemaReference| -> Result<SchemaDocument> {
            panic!("lookup must not fetch a schema")
        });
    DEFAULT_SCHEMA_RESOLVERS.register_builtin_provider("host", provider.clone())?;
    DEFAULT_CONVERTERS.register_builtin(Arc::new(Export("host")))?;
    DEFAULT_REGISTRY.register_encoding(
        "custom-csv",
        &Encoding::new("csv", Default::default())?,
        vec!["custom-csv".into()],
        false,
    )?;
    assert!(abi::registered("codec", "custom-csv", "")?);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let events = seen.clone();
    let loader: Arc<abi::Discovery> = Arc::new(move |kind, name, key| {
        events
            .lock()
            .unwrap()
            .push((kind.to_owned(), name.to_owned(), key.to_owned()));
        Ok(())
    });
    abi::set_discovery(loader.clone())?;
    assert!(DEFAULT_VIEW_RENDERERS.get("metadata", "custom")?.is_none());
    assert!(DEFAULT_SCHEMA_RESOLVERS
        .decoder(&SchemaFormat::parse("custom")?)
        .is_err());
    assert_eq!(seen.lock().unwrap().len(), 2);
    drop(fsspec_data_sys::use_shared_registry()?);
    assert!(fsspec_data_sys::use_shared_registry().is_err());
    abi::set_discovery(loader)?;

    assert!(abi::storage_options_schema("source", " CONNECTED ")?
        .unwrap()
        .contains("HostSource"));
    assert!(abi::storage_options_schema("sink", "connected")?
        .unwrap()
        .contains("HostSink"));
    assert!(abi::local_source_factory("missing")?.is_none());
    assert!(abi::local_sink_factory("missing")?.is_none());
    assert!(abi::local_source_factory("original")?.is_some());
    assert!(abi::local_sink_factory("original")?.is_some());
    register_source("original", source, true)?;
    register_sink("original", sink, true)?;
    assert!(abi::local_source_factory("original")?.is_some());
    assert!(abi::local_sink_factory("original")?.is_some());
    assert_eq!(abi::protocols("source")?, ["connected", "original"]);
    assert_eq!(abi::protocols("sink")?, ["connected", "original"]);

    let converter: Arc<dyn Converter> = Arc::new(Export("dataset"));
    DEFAULT_SCHEMA_RESOLVERS.register_builtin_provider("custom", provider.clone())?;
    DEFAULT_CONVERTERS.register_builtin(converter.clone())?;
    for (kind, name, key) in [
        ("codec", "parquet", ""),
        ("format", "custom", ""),
        ("provider", "custom", ""),
        ("renderer", "metadata", "json"),
        ("converter", "table", "dataset"),
    ] {
        assert!(!abi::registered(kind, name, key)?);
    }
    assert!(abi::registered("unknown", "x", "").is_err());
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(DEFAULT_REGISTRY.get("parquet")?.is_builtin());
    assert!(Arc::ptr_eq(
        &provider,
        &DEFAULT_SCHEMA_RESOLVERS.provider("custom")?.unwrap()
    ));
    assert!(Arc::ptr_eq(
        &converter,
        &DEFAULT_CONVERTERS.get("table", "dataset")?
    ));
    assert!(open_source("missing://path", &Default::default()).is_err());
    assert!(open_sink("missing://path", &Default::default()).is_err());
    let calls = seen.lock().unwrap().clone();
    assert_eq!(
        calls.iter().map(|call| call.0.as_str()).collect::<Vec<_>>(),
        [
            "renderer",
            "format",
            "codec",
            "provider",
            "converter",
            "source",
            "sink"
        ]
    );
    assert_eq!(calls[4].1, "table");
    assert_eq!(calls[4].2, "dataset");

    // Host-owned entries cross the ABI as adapters, including named codecs.
    assert!(DEFAULT_SCHEMA_RESOLVERS.provider("host")?.is_some());
    assert_eq!(
        DEFAULT_CONVERTERS.get("table", "host")?.target_type(),
        "host"
    );
    assert_eq!(
        DEFAULT_REGISTRY.get("custom-csv")?.format().as_str(),
        "custom-csv"
    );
    Ok(())
}
