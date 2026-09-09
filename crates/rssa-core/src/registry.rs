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
    Downloader, DownloaderFactory, Exporter, ExporterFactory, Job, JobFactory, JobParam,
    PluginConfig, PluginKind, PluginMeta, Stage, StageFactory,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// All plugins available to this binary, keyed by name within each kind.
#[derive(Default)]
pub struct Registry {
    downloaders: BTreeMap<&'static str, Arc<dyn DownloaderFactory>>,
    stages: BTreeMap<&'static str, Arc<dyn StageFactory>>,
    exporters: BTreeMap<&'static str, Arc<dyn ExporterFactory>>,
    jobs: BTreeMap<&'static str, Arc<dyn JobFactory>>,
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

    /// Build a job instance.
    pub fn job(&self, name: &str, cfg: &PluginConfig) -> Result<Arc<dyn Job>> {
        self.jobs
            .get(name)
            .ok_or_else(|| Error::UnknownPlugin {
                kind: "job",
                name: name.to_string(),
            })?
            .build(cfg)
    }

    /// What a job accepts, so a caller's arguments can be checked before the
    /// job starts rather than inside it.
    pub fn job_params(&self, name: &str) -> Option<&'static [JobParam]> {
        self.jobs.get(name).map(|f| f.params())
    }

    pub fn has_job(&self, name: &str) -> bool {
        self.jobs.contains_key(name)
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
        out.extend(self.jobs.values().map(|f| f.meta().clone()));
        out
    }

    pub fn names(&self, kind: PluginKind) -> Vec<&'static str> {
        match kind {
            PluginKind::Downloader => self.downloaders.keys().copied().collect(),
            PluginKind::Stage => self.stages.keys().copied().collect(),
            PluginKind::Exporter => self.exporters.keys().copied().collect(),
            PluginKind::Job => self.jobs.keys().copied().collect(),
        }
    }
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("downloaders", &self.downloaders.keys())
            .field("stages", &self.stages.keys())
            .field("exporters", &self.exporters.keys())
            .field("jobs", &self.jobs.keys())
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

    pub fn job<F: JobFactory>(mut self, factory: F) -> Self {
        self.add_job(Arc::new(factory));
        self
    }

    pub fn jobs(mut self, factories: Vec<Arc<dyn JobFactory>>) -> Self {
        for f in factories {
            self.add_job(f);
        }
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

    fn add_job(&mut self, f: Arc<dyn JobFactory>) {
        let name = f.meta().name;
        if self.registry.jobs.insert(name, f).is_some() {
            self.conflicts.push(format!("job `{name}`"));
        }
    }
}
