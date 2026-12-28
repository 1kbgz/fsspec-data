//! The native registry owns the entries. Its host can supply lazy plugin discovery.
use super::{
    dispatch::{self, Object},
    operation::*,
    *,
};
use crate::{
    DEFAULT_CONVERTERS, DEFAULT_REGISTRY, DEFAULT_SCHEMA_RESOLVERS, DEFAULT_SINKS, DEFAULT_SOURCES,
    DEFAULT_VIEW_RENDERERS,
};

pub type Discovery = dyn Fn(&str, &str, &str) -> Result<()> + Send + Sync;

/// Install the host's entry point loader. The keys are (kind, name, secondary key).
pub fn set_discovery(loader: Arc<Discovery>) -> Result<()> {
    if let Some(registry) = SHARED.get() {
        let child = dispatch::export(Object::Discovery(loader));
        registry.call(SET_DISCOVERY, Value::Null, Some(&child), None, None)?;
    } else {
        install(loader);
    }
    Ok(())
}

pub(super) fn install(loader: Arc<Discovery>) {
    let d = loader.clone();
    DEFAULT_SOURCES.set_discovery(Arc::new(move |name| d("source", name, "")));
    let d = loader.clone();
    DEFAULT_SINKS.set_discovery(Arc::new(move |name| d("sink", name, "")));
    let d = loader.clone();
    DEFAULT_REGISTRY.set_discovery(Arc::new(move |name| d("codec", name, "")));
    let d = loader.clone();
    DEFAULT_SCHEMA_RESOLVERS.set_discovery(Arc::new(move |kind, name| d(kind, name, "")));
    let d = loader.clone();
    DEFAULT_CONVERTERS.set_discovery(Arc::new(move |source, target| {
        d("converter", source, target)
    }));
    DEFAULT_VIEW_RENDERERS
        .set_discovery(Arc::new(move |facet, name| loader("renderer", facet, name)));
}

/// Check explicit entries without invoking discovery or including built-in fallbacks.
pub fn registered(kind: &str, name: &str, key: &str) -> Result<bool> {
    if let Some(registry) = SHARED.get() {
        return Ok(serde_json::from_value(
            registry.json(IS_REGISTERED, json!([kind, name, key]))?,
        )?);
    }
    registered_local(kind, name, key)
}

pub(super) fn registered_local(kind: &str, name: &str, key: &str) -> Result<bool> {
    Ok(match kind {
        "format" => DEFAULT_SCHEMA_RESOLVERS.registered_format(name)?.is_some(),
        "provider" => DEFAULT_SCHEMA_RESOLVERS
            .registered_provider(name)?
            .is_some(),
        "codec" => DEFAULT_REGISTRY.registered(name)?.is_some(),
        "converter" => DEFAULT_CONVERTERS.registered(name, key)?.is_some(),
        "renderer" => DEFAULT_VIEW_RENDERERS.registered(name, key)?.is_some(),
        _ => return Err(invalid("unknown registry kind")),
    })
}

/// List source or sink protocols without loading plugins.
pub fn protocols(kind: &str) -> Result<Vec<String>> {
    let op = match kind {
        "source" => SOURCES,
        "sink" => SINKS,
        _ => return Err(invalid("invalid registry kind")),
    };
    match SHARED.get() {
        Some(registry) => Ok(serde_json::from_value(registry.json(op, json!({}))?)?),
        None if op == SOURCES => Ok(DEFAULT_SOURCES.protocols()),
        None => Ok(DEFAULT_SINKS.protocols()),
    }
}

/// Inspect the selected native factory through the installed registry.
/// Legacy registries respond to `SOURCES` with a list and have no schema support.
pub fn storage_options_schema(kind: &str, protocol: &str) -> Result<Option<String>> {
    let protocol = crate::source_registry::normalize_protocol(protocol)?;
    if !matches!(kind, "source" | "sink") {
        return Err(invalid("invalid registry kind"));
    }
    if let Some(registry) = SHARED.get() {
        let advertised = registry.json(SOURCES, json!({"capabilities": true}))?;
        if advertised["storage_options_schema"].as_u64() != Some(1) {
            return Ok(None);
        }
        return Ok(serde_json::from_value(
            registry.json(STORAGE_OPTIONS_SCHEMA, json!([kind, protocol]))?,
        )?);
    }
    storage_options_schema_local(kind, &protocol)
}

pub(super) fn storage_options_schema_local(kind: &str, protocol: &str) -> Result<Option<String>> {
    match kind {
        "source" => DEFAULT_SOURCES.storage_options_schema(protocol),
        "sink" => DEFAULT_SINKS.storage_options_schema(protocol),
        _ => Err(invalid("invalid registry kind")),
    }
}

pub(super) fn factory_registration(protocol: &str, replace: bool, schema: Option<&str>) -> Value {
    let mut args = json!({"protocol": protocol, "replace": replace});
    if let Some(schema) = schema {
        args["storage_options_schema"] = json!({"version": 1, "schema": schema});
    }
    args
}

pub(super) fn advertised_schema(args: &Value) -> Result<Option<String>> {
    let capability = &args["storage_options_schema"];
    if capability["version"].as_u64() != Some(1) {
        return Ok(None);
    }
    let schema = capability["schema"]
        .as_str()
        .ok_or_else(|| invalid("missing storage options schema"))?;
    Ok(Some(schema.to_owned()))
}
