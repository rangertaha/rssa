//! Plugin introspection: what this binary actually has installed.
//!
//! The framework being visible at runtime, rather than only in source, is what
//! makes `[downloaders.x]` in a config file debuggable.

use super::{ApiResult, AppState};
use axum::extract::State;
use axum::Json;
use rssa_core::bus::Event;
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

    let config = &state.engine.config;
    let mut views = Vec::new();

    for meta in state.engine.registry.describe() {
        let enabled = match meta.kind {
            PluginKind::Downloader => config.downloaders.get(meta.name).is_some_and(|s| s.enabled),
            PluginKind::Exporter => config.exporters.get(meta.name).is_some_and(|s| s.enabled),
            PluginKind::Stage => config.pipeline.stages.iter().any(|s| s == meta.name),
        };

        let health = health_of(&state, &meta).await;

        // Anything not well is worth telling the TUI about without it having to
        // poll this endpoint. This is also the publisher `Event::PluginHealth`
        // never had — the TUI has handled it since the day it was written.
        if !matches!(health, Health::Ok) {
            state.engine.events.publish(Event::PluginHealth {
                kind: meta.kind,
                name: meta.name.to_string(),
                health: health.clone(),
                at: chrono::Utc::now(),
            });
        }

        views.push(PluginView {
            meta,
            enabled,
            health,
        });
    }

    Ok(Json(views))
}

/// Build a plugin with its configured options and ask how it is.
///
/// Building it is the point: a plugin whose configuration cannot produce an
/// instance — an enabled webhook with no URL — is exactly the case an operator
/// needs surfaced, and it stays invisible if we only report registered names.
async fn health_of(state: &AppState, meta: &PluginMeta) -> Health {
    use rssa_core::plugin::PluginKind;

    let config = &state.engine.config;
    let registry = &state.engine.registry;

    match meta.kind {
        PluginKind::Downloader => {
            match registry.downloader(meta.name, &config.downloader_config(meta.name)) {
                Ok(plugin) => plugin.health().await,
                Err(e) => Health::Down {
                    reason: e.to_string(),
                },
            }
        }
        PluginKind::Stage => match registry.stage(meta.name, &config.stage_config(meta.name)) {
            Ok(plugin) => plugin.health().await,
            Err(e) => Health::Down {
                reason: e.to_string(),
            },
        },
        PluginKind::Exporter => {
            match registry.exporter(meta.name, &config.exporter_config(meta.name)) {
                Ok(plugin) => plugin.health().await,
                Err(e) => Health::Down {
                    reason: e.to_string(),
                },
            }
        }
    }
}
