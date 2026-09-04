//! Plugin introspection: what this binary actually has installed.
//!
//! The framework being visible at runtime, rather than only in source, is what
//! makes `[downloaders.x]` in a config file debuggable.

use super::{ApiResult, AppState};
use axum::extract::State;
use axum::Json;
use rssa_core::plugin::PluginMeta;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct PluginView {
    #[serde(flatten)]
    pub meta: PluginMeta,
    /// Whether the config enables it.
    pub enabled: bool,
}

pub async fn list(State(state): State<AppState>) -> ApiResult<Json<Vec<PluginView>>> {
    use rssa_core::plugin::PluginKind;

    let config = &state.engine.config;
    let views = state
        .engine
        .registry
        .describe()
        .into_iter()
        .map(|meta| {
            let enabled = match meta.kind {
                PluginKind::Downloader => {
                    config.downloaders.get(meta.name).is_some_and(|s| s.enabled)
                }
                PluginKind::Exporter => config.exporters.get(meta.name).is_some_and(|s| s.enabled),
                PluginKind::Stage => config.pipeline.stages.iter().any(|s| s == meta.name),
            };
            PluginView { meta, enabled }
        })
        .collect();

    Ok(Json(views))
}
