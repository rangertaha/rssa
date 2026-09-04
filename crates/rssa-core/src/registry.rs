//! The plugin registry.
//!
//! Registration is explicit rather than magic (no `inventory`, no linker
//! sections): ordering is deterministic, tests can build a registry containing
//! exactly one stub downloader, and a third party adds a plugin with one call.
//!
//! ```ignore
//! # use rssa_core::registry::Registry;
//! let registry = Registry::builder()
//!     .downloaders(rssa_plugins::downloaders())
//!     .stages(rssa_plugins::stages())
//!     .exporters(rssa_plugins::exporters())
//!     .exporter(my_crate::MyExporterFactory)   // third-party plugin
//!     .build()?;
//! # Ok::<(), rssa_core::Error>(())
//! ```

use crate::error::{Error, Result};
use crate::plugin::{
    Downloader, DownloaderFactory, Exporter, ExporterFactory, PluginConfig, PluginKind, PluginMeta,
    Stage, StageFactory,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// All plugins available to this binary, keyed by name within each kind.
#[derive(Default)]
pub struct Registry {
    downloaders: BTreeMap<&'static str, Arc<dyn DownloaderFactory>>,
    stages: BTreeMap<&'static str, Arc<dyn StageFactory>>,
    exporters: BTreeMap<&'static str, Arc<dyn ExporterFactory>>,
}

impl Registry {
    pub fn builder() -> RegistryBuilder {
        RegistryBuilder::default()
    }

    /// Build a configured downloader instance.
    pub fn downloader(&self, name: &str, cfg: &PluginConfig) -> Result<Arc<dyn Downloader>> {
        self.downloaders
            .get(name)
            .ok_or_else(|| Error::UnknownPlugin {
                kind: "downloader",
                name: name.to_string(),
            })?
            .build(cfg)
    }

    /// Build a configured pipeline stage instance.
    pub fn stage(&self, name: &str, cfg: &PluginConfig) -> Result<Arc<dyn Stage>> {
        self.stages
            .get(name)
            .ok_or_else(|| Error::UnknownPlugin {
                kind: "stage",
                name: name.to_string(),
            })?
            .build(cfg)
    }

    /// Build a configured exporter instance.
    pub fn exporter(&self, name: &str, cfg: &PluginConfig) -> Result<Arc<dyn Exporter>> {
        self.exporters
            .get(name)
            .ok_or_else(|| Error::UnknownPlugin {
                kind: "exporter",
                name: name.to_string(),
            })?
            .build(cfg)
    }

    pub fn has_downloader(&self, name: &str) -> bool {
        self.downloaders.contains_key(name)
    }

    pub fn has_stage(&self, name: &str) -> bool {
        self.stages.contains_key(name)
    }

    pub fn has_exporter(&self, name: &str) -> bool {
        self.exporters.contains_key(name)
    }

    /// Everything registered, for `GET /api/v1/plugins` and the TUI.
    pub fn describe(&self) -> Vec<PluginMeta> {
        let mut out = Vec::new();
        out.extend(self.downloaders.values().map(|f| f.meta().clone()));
        out.extend(self.stages.values().map(|f| f.meta().clone()));
        out.extend(self.exporters.values().map(|f| f.meta().clone()));
        out
    }

    pub fn names(&self, kind: PluginKind) -> Vec<&'static str> {
        match kind {
            PluginKind::Downloader => self.downloaders.keys().copied().collect(),
            PluginKind::Stage => self.stages.keys().copied().collect(),
            PluginKind::Exporter => self.exporters.keys().copied().collect(),
        }
    }
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("downloaders", &self.downloaders.keys())
            .field("stages", &self.stages.keys())
            .field("exporters", &self.exporters.keys())
            .finish()
    }
}

/// Collects plugins, rejecting duplicate names within a kind.
#[derive(Default)]
pub struct RegistryBuilder {
    registry: Registry,
    conflicts: Vec<String>,
}

impl RegistryBuilder {
    pub fn downloader<F: DownloaderFactory>(mut self, factory: F) -> Self {
        self.add_downloader(Arc::new(factory));
        self
    }

    pub fn stage<F: StageFactory>(mut self, factory: F) -> Self {
        self.add_stage(Arc::new(factory));
        self
    }

    pub fn exporter<F: ExporterFactory>(mut self, factory: F) -> Self {
        self.add_exporter(Arc::new(factory));
        self
    }

    pub fn downloaders(mut self, factories: Vec<Arc<dyn DownloaderFactory>>) -> Self {
        for f in factories {
            self.add_downloader(f);
        }
        self
    }

    pub fn stages(mut self, factories: Vec<Arc<dyn StageFactory>>) -> Self {
        for f in factories {
            self.add_stage(f);
        }
        self
    }

    pub fn exporters(mut self, factories: Vec<Arc<dyn ExporterFactory>>) -> Self {
        for f in factories {
            self.add_exporter(f);
        }
        self
    }

    /// Fails if two plugins of the same kind claim the same name — a silent
    /// override would be very hard to debug in a plugin system.
    pub fn build(self) -> Result<Registry> {
        if !self.conflicts.is_empty() {
            return Err(Error::config(format!(
                "duplicate plugin registrations: {}",
                self.conflicts.join(", ")
            )));
        }
        Ok(self.registry)
    }

    fn add_downloader(&mut self, f: Arc<dyn DownloaderFactory>) {
        let name = f.meta().name;
        if self.registry.downloaders.insert(name, f).is_some() {
            self.conflicts.push(format!("downloader `{name}`"));
        }
    }

    fn add_stage(&mut self, f: Arc<dyn StageFactory>) {
        let name = f.meta().name;
        if self.registry.stages.insert(name, f).is_some() {
            self.conflicts.push(format!("stage `{name}`"));
        }
    }

    fn add_exporter(&mut self, f: Arc<dyn ExporterFactory>) {
        let name = f.meta().name;
        if self.registry.exporters.insert(name, f).is_some() {
            self.conflicts.push(format!("exporter `{name}`"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{Batch, ExportReport};
    use async_trait::async_trait;

    struct Noop;

    #[async_trait]
    impl Exporter for Noop {
        async fn export(&self, _batch: &Batch) -> Result<ExportReport> {
            Ok(ExportReport::default())
        }
    }

    struct NoopFactory(&'static PluginMeta);

    impl ExporterFactory for NoopFactory {
        fn meta(&self) -> &'static PluginMeta {
            self.0
        }
        fn build(&self, _cfg: &PluginConfig) -> Result<Arc<dyn Exporter>> {
            Ok(Arc::new(Noop))
        }
    }

    const A: PluginMeta = PluginMeta {
        name: "a",
        kind: PluginKind::Exporter,
        version: "0",
        description: "",
    };

    #[test]
    fn unknown_plugin_is_an_error_naming_the_kind() {
        let reg = Registry::builder().build().unwrap();
        match reg.exporter("nope", &PluginConfig::empty()) {
            Err(e) => assert!(matches!(
                e,
                Error::UnknownPlugin {
                    kind: "exporter",
                    ..
                }
            )),
            Ok(_) => panic!("an empty registry must not resolve a plugin"),
        }
    }

    #[test]
    fn duplicate_names_are_rejected_rather_than_silently_overriding() {
        let err = Registry::builder()
            .exporter(NoopFactory(&A))
            .exporter(NoopFactory(&A))
            .build()
            .unwrap_err();
        assert!(err.to_string().contains("exporter `a`"), "{err}");
    }

    #[test]
    fn describe_lists_registered_plugins() {
        let reg = Registry::builder()
            .exporter(NoopFactory(&A))
            .build()
            .unwrap();
        assert_eq!(reg.describe().len(), 1);
        assert!(reg.has_exporter("a"));
    }
}
