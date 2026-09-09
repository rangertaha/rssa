//! Plugin introspection: what this binary actually has installed.
//!
//! The framework being visible at runtime, rather than only in source, is what
//! makes `[downloaders.x]` in a config file debuggable.

use super::{ApiResult, AppState};
use axum::extract::State;
use axum::Json;
use rssa_core::plugin::{Health, PluginMeta};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct PluginView {
    #[serde(flatten)]
    pub meta: PluginMeta,
    /// Whether the config enables it.
    pub enabled: bool,
    /// What the plugin says about itself right now.
    ///
    /// `Downloader::health`, `Stage::health` and `Exporter::health` were
    /// documented as feeding exactly this and were called from nowhere, so a
    /// NATS exporter that had lost its broker reported nothing at all. An
    /// unbuildable plugin — a webhook with no URL, say — reports `Down` rather
    /// than vanishing from the list, because "not there" and "misconfigured"
    /// are different problems for whoever is reading.
    pub health: Health,
}

pub async fn list(State(state): State<AppState>) -> ApiResult<Json<Vec<PluginView>>> {
    use rssa_core::plugin::PluginKind;
    use std::collections::HashMap;

    let config = &state.engine.config;

    // Health of the instances the engine is ACTUALLY running, not of freshly
    // built ones. A fresh `NatsExporter` connects lazily, so asking it reported
    // "not connected yet" whatever the live broker was doing — a healthy one
    // looked degraded, and a dropped one still went unnoticed.
    let live: HashMap<String, Health> = state
        .engine
        .exporter_health()
        .await
        .into_iter()
        .chain(state.engine.stage_health().await)
        .collect();

    let mut views = Vec::new();

    for meta in state.engine.registry.describe() {
        let enabled = match meta.kind {
            PluginKind::Downloader => config.downloaders.get(meta.name).is_some_and(|s| s.enabled),
            PluginKind::Exporter => config.exporters.get(meta.name).is_some_and(|s| s.enabled),
            PluginKind::Stage => config.pipeline.stages.iter().any(|s| s == meta.name),
            // A job is not switched on or off — it is invoked. There is no
            // config list to be absent from, and reporting one as "disabled"
            // because it is not currently running would say the opposite of
            // what is true: it is available, and nothing has asked for it.
            PluginKind::Job => true,
        };

        let health = match live.get(meta.name) {
            // A running instance speaks for itself.
            Some(health) => health.clone(),
            // Not running. For anything disabled that is the whole story — a
            // plugin the operator switched off is not unhealthy, and reporting
            // it as Down filled the TUI log with warnings about a webhook
            // nobody configured.
            None if !enabled => Health::Ok,
            // Enabled but with no live instance: a downloader, which is built
            // per fetch. Whether its configuration can produce one is the
            // useful thing to say, and it catches misconfiguration.
            None => downloader_health(&state, &meta).await,
        };

        views.push(PluginView {
            meta,
            enabled,
            health,
        });
    }

    Ok(Json(views))
}

/// Ask a downloader how it is.
///
/// Downloaders are built per fetch, so unlike exporters and stages there is no
/// long-lived instance to consult. One is built here — which also reports a
/// configuration that cannot produce an instance at all, e.g. a required option
/// missing — and then actually ASKED. An earlier version built it and threw it
/// away, so a downloader author who implemented `health()` to report a dead
/// upstream got silence, while the endpoint claimed to surface exactly that.
async fn downloader_health(state: &AppState, meta: &PluginMeta) -> Health {
    use rssa_core::plugin::PluginKind;

    if meta.kind != PluginKind::Downloader {
        return Health::Ok;
    }

    match state
        .engine
        .registry
        .downloader(meta.name, &state.engine.config.downloader_config(meta.name))
    {
        Ok(downloader) => downloader.health().await,
        Err(e) => Health::Down {
            reason: e.to_string(),
        },
    }
}
