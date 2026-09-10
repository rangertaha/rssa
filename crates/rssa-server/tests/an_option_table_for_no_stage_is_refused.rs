//! `[pipeline.options.<x>]` must name a registered stage.
//!
//! `[pipeline.options.fingerprint]` outlived the stage it configured. An
//! operator's `per_source = true` there was accepted at startup and read by
//! nothing, so the same story in two feeds was quietly folded into one where
//! it had been stored twice — the exact behaviour the option existed to
//! choose. A table nothing reads is refused at preflight, where a
//! misconfiguration is a message.

use rssa_core::config::{Config, PluginSection};

#[tokio::test]
async fn an_options_table_for_an_unregistered_stage_is_refused() {
    let store = rssa_store::Store::memory().await.expect("a store");
    let registry = rssa_plugins::registry(store).expect("the shipped registry");

    let mut config = Config::default();
    let mut options = toml::Table::new();
    options.insert("per_source".into(), toml::Value::Boolean(true));
    config.pipeline.options.insert(
        "fingerprint".into(),
        PluginSection {
            enabled: true,
            options,
        },
    );

    let error = rssa_server::engine::preflight(&config, &registry)
        .expect_err("an options table nothing reads must not start");
    let message = error.to_string();
    assert!(
        message.contains("[pipeline.options.fingerprint]") && message.contains("not registered"),
        "the refusal names the table and the reason: {message}"
    );

    // And the shipped defaults, which name only real stages, still start.
    rssa_server::engine::preflight(&Config::default(), &registry)
        .expect("the default configuration passes preflight");
}
