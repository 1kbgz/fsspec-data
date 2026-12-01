//! Named renderers for document facets of a data view.
use crate::{DataFormat, Result};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock, RwLock},
};

/// Render a JSON-compatible metadata object, schema description, or index row array.
pub trait ViewRenderer: Send + Sync {
    fn render(&self, value: &Value) -> Result<Vec<u8>>;
}
impl<F> ViewRenderer for F
where
    F: Fn(&Value) -> Result<Vec<u8>> + Send + Sync,
{
    fn render(&self, value: &Value) -> Result<Vec<u8>> {
        self(value)
    }
}
pub type ViewRendererDiscovery = dyn Fn(&str, &str) -> Result<()> + Send + Sync;
type Entries = BTreeMap<(String, String), Arc<dyn ViewRenderer>>;

/// Explicit registrations override lazy discoveries and built-in JSON renderers.
#[derive(Default)]
pub struct ViewRendererRegistry {
    entries: RwLock<Entries>,
    discovery: RwLock<Option<Arc<ViewRendererDiscovery>>>,
    shared: bool,
}
impl std::fmt::Debug for ViewRendererRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewRendererRegistry")
            .finish_non_exhaustive()
    }
}
pub(crate) fn key(facet: &str, name: &str) -> Result<(String, String)> {
    let facet = facet.trim().to_ascii_lowercase();
    if !["metadata", "schema", "index"].contains(&facet.as_str()) {
        return Err(invalid("renderer facet must be metadata, schema, or index"));
    }
    Ok((facet, DataFormat::new(name)?.as_str().into()))
}
impl ViewRendererRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_discovery(&self, discovery: Arc<ViewRendererDiscovery>) {
        let old = self
            .discovery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .replace(discovery);
        drop(old);
    }
    pub fn register<R: ViewRenderer + 'static>(
        &self,
        facet: &str,
        name: &str,
        renderer: R,
        replace: bool,
    ) -> Result<()> {
        self.register_shared(facet, name, Arc::new(renderer), replace)
    }
    pub fn register_shared(
        &self,
        facet: &str,
        name: &str,
        renderer: Arc<dyn ViewRenderer>,
        replace: bool,
    ) -> Result<()> {
        let (facet, name) = key(facet, name)?;
        if self.shared {
            if let Some(result) = crate::registry_abi::shared_register_renderer(
                &facet,
                &name,
                renderer.clone(),
                replace,
            ) {
                return result;
            }
        }
        let old = {
            let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
            let key = (facet, name);
            if entries.contains_key(&key) && !replace {
                return Err(invalid("view renderer is already registered"));
            }
            entries.insert(key, renderer)
        };
        drop(old);
        Ok(())
    }
    /// Explicit local registrations, without discovery or built-in fallback.
    pub fn registered(&self, facet: &str, name: &str) -> Result<Option<Arc<dyn ViewRenderer>>> {
        Ok(self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key(facet, name)?)
            .cloned())
    }
    pub fn get(&self, facet: &str, name: &str) -> Result<Option<Arc<dyn ViewRenderer>>> {
        let (facet, name) = key(facet, name)?;
        if self.shared {
            if let Some(result) = crate::registry_abi::shared_renderer(&facet, &name) {
                return result;
            }
        }
        if let Some(renderer) = self.registered(&facet, &name)? {
            return Ok(Some(renderer));
        }
        let discovery = self
            .discovery
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(discovery) = discovery {
            discovery(&facet, &name)?;
        }
        if let Some(renderer) = self.registered(&facet, &name)? {
            return Ok(Some(renderer));
        }
        Ok((name == "json").then(|| {
            Arc::new(|value: &Value| Ok(serde_json::to_vec(value)?)) as Arc<dyn ViewRenderer>
        }))
    }
    /// Installed (facet, format) pairs; does not import entry points.
    pub fn names(&self) -> Result<Vec<(String, String)>> {
        if self.shared {
            if let Some(result) = crate::registry_abi::shared_renderer_names() {
                return result;
            }
        }
        let mut names: std::collections::BTreeSet<_> = self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        names.extend(["metadata", "schema", "index"].map(|facet| (facet.into(), "json".into())));
        Ok(names.into_iter().collect())
    }
}
pub static DEFAULT_VIEW_RENDERERS: LazyLock<Arc<ViewRendererRegistry>> = LazyLock::new(|| {
    Arc::new(ViewRendererRegistry {
        shared: true,
        ..Default::default()
    })
});
pub fn register_view_renderer<R: ViewRenderer + 'static>(
    facet: &str,
    name: &str,
    renderer: R,
    replace: bool,
) -> Result<()> {
    DEFAULT_VIEW_RENDERERS.register(facet, name, renderer, replace)
}

fn invalid(message: &str) -> crate::InterchangeError {
    fsspec_rs::FsError::InvalidArgument(message.into()).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registration_retains_handles_and_scopes_formats_to_facets() -> Result<()> {
        let registry = Arc::new(ViewRendererRegistry::new());
        assert_eq!(
            registry
                .get("metadata", "json")?
                .unwrap()
                .render(&json!({"a":1}))?,
            br#"{"a":1}"#
        );
        assert!(registry.get("metadata", "missing")?.is_none());
        assert!(registry
            .register("table", "txt", |_: &Value| Ok(vec![]), false)
            .is_err());
        assert!(registry
            .register("schema", "../txt", |_: &Value| Ok(vec![]), false)
            .is_err());
        registry.register(" Metadata ", "TXT", |_: &Value| Ok(b"old".to_vec()), false)?;
        let old = registry.get("metadata", "txt")?.unwrap();
        assert!(registry
            .register("metadata", "txt", |_: &Value| Ok(vec![]), false)
            .is_err());
        registry.register("metadata", "txt", |_: &Value| Ok(b"new".to_vec()), true)?;
        assert_eq!(old.render(&Value::Null)?, b"old");
        assert_eq!(
            registry
                .get("metadata", "txt")?
                .unwrap()
                .render(&Value::Null)?,
            b"new"
        );
        assert!(registry.get("schema", "txt")?.is_none());
        assert!(registry
            .names()?
            .contains(&("metadata".into(), "txt".into())));
        let weak = Arc::downgrade(&registry);
        registry.set_discovery(Arc::new(move |facet, name| {
            if name == "lazy" {
                weak.upgrade().unwrap().register(
                    facet,
                    name,
                    |v: &Value| Ok(v.to_string().into_bytes()),
                    false,
                )?;
            }
            Ok(())
        }));
        assert_eq!(
            registry
                .get("schema", "lazy")?
                .unwrap()
                .render(&json!(42))?,
            b"42"
        );
        Ok(())
    }
}
