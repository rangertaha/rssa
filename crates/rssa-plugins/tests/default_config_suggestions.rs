//! Every option `config/config.default.toml` suggests must actually exist.
//!
//! The shipped file is a commented template: the sections are there, most
//! options are shown commented out with a realistic value, and a user
//! configures rssa by uncommenting the lines they want. There is a test in
//! `rssa-core` that the file parses — but it parses it **as shipped**, with the
//! suggestions still commented, so the suggestions themselves were checked by
//! nothing.
//!
//! That is how `url = "…"` came to be recommended under `[downloaders.jsonapi]`
//! where the plugin's `deny_unknown_fields` rejects it. The shipped file parsed,
//! the documented example did not, and a user who followed the comments got a
//! daemon that refused to start.
//!
//! ## Why this test lives here and not next to the config
//!
//! Because `Config` cannot catch it. `PluginSection` flattens everything except
//! `enabled` into an opaque `toml::Table` — that is what keeps plugin options
//! out of `rssa-core` — so at the `Config` level any key at all is valid. The
//! rejection happens later, when the plugin deserializes its own options type.
//! Only a crate that can build the plugins can ask the question, and the
//! `rssa-core` test that looked like it was covering this could not have been.

use rssa_core::config::Config;
use rssa_core::registry::Registry;
use rssa_store::Store;

/// The shipped template with every suggestion turned on.
///
/// A line counts as a suggestion when what follows the `#` is a table header or
/// a `key = value` — with the spaces, which is how every option in the file is
/// written and which a shell example like `RSSA_X=1 rssa server` is not.
/// Uncommenting them in place keeps their order, so a commented sub-table still
/// encloses the keys beneath it.
fn everything_uncommented() -> String {
    let shipped = rssa_core::config::default_config_toml();
    let out: Vec<String> = shipped
        .lines()
        .map(|line| {
            let Some(rest) = line.trim_start().strip_prefix('#') else {
                return line.to_string();
            };
            let rest = rest.trim_start();
            let is_toml = rest.starts_with('[')
                || rest.split_once(" = ").is_some_and(|(key, _)| {
                    let key = key.trim();
                    !key.is_empty()
                        && key
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                });
            if is_toml {
                rest.to_string()
            } else {
                line.to_string()
            }
        })
        .collect();
    out.join("\n")
}

async fn registry(store: Store) -> Registry {
    let store = store;
    Registry::builder()
        .downloaders(rssa_plugins::downloaders::builtin())
        .stages(rssa_plugins::stages::builtin(store.clone()))
        .exporters(rssa_plugins::exporters::builtin(store))
        .build()
        .expect("the built-in registry")
}

#[tokio::test]
async fn every_suggested_option_is_accepted_by_the_plugin_it_names() {
    let uncommented = everything_uncommented();
    assert_ne!(
        uncommented,
        rssa_core::config::default_config_toml(),
        "nothing was uncommented, so this test would pass against anything"
    );

    let config: Config = toml::from_str(&uncommented)
        .expect("the template with its suggestions turned on must still be valid TOML");

    let store = Store::memory().await.expect("in-memory store");
    let registry = registry(store).await;

    let mut failures = Vec::new();

    // Every section, not only the enabled ones: a suggestion under a disabled
    // plugin is still a suggestion, and `enabled = true` is one edit away.
    for (name, section) in &config.downloaders {
        if let Err(e) = registry.downloader(name, &section.plugin_config()) {
            failures.push(format!("[downloaders.{name}] — {e}"));
        }
    }
    for (name, section) in &config.exporters {
        if let Err(e) = registry.exporter(name, &section.plugin_config()) {
            failures.push(format!("[exporters.{name}] — {e}"));
        }
    }
    for name in &config.pipeline.stages {
        if let Err(e) = registry.stage(name, &config.stage_config(name)) {
            failures.push(format!("[pipeline.options.{name}] — {e}"));
        }
    }

    assert!(
        failures.is_empty(),
        "config/config.default.toml suggests options the plugin rejects:\n\n  {}\n\n\
         A user who uncomments one of these gets a daemon that refuses to \n\
         start, and the shipped file still parses, so nothing else notices.",
        failures.join("\n  ")
    );
}
