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
//!
//! ## And every other TOML the project prints
//!
//! The first version of this file enumerated exactly one artifact — the shipped
//! template — and left the twelve fenced ```toml blocks in `docs/` and
//! `README.md` unchecked, which are the ones a user actually reads. One of them
//! was already wrong: the "complete configuration file" in `docs/config.md`
//! carried seven lines of the form `[downloaders.feed]      { enabled = true }`,
//! which is not TOML — an inline table cannot follow a table header — so anyone
//! copying the Reference section got a daemon that refused to start. That is
//! the same defect as the one above, one file over, and it was introduced after
//! the guard for the first one landed.
//!
//! Fenced blocks are a mechanically enumerable population, so they are
//! enumerated. Fragments are fine: `Config` defaults every field, so a block
//! showing one section still parses and still answers the unknown-key question.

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

/// Every ```toml block in the documentation, as `(file, line, info, source)`.
///
/// `info` is what follows the fence's `toml`, and it names the schema the block
/// is written against — empty for a configuration file, `rules` for a
/// `rssa feed rules --from` file. Without it the checker had one schema and
/// assumed every TOML block in `docs/` was a config; the first block that
/// wasn't would have had to be either deleted or exempted, and an exemption
/// list is how a guard stops guarding.
fn documented_toml_blocks() -> Vec<(String, usize, String, String)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels up")
        .to_path_buf();

    let mut files = vec![root.join("README.md")];
    if let Ok(entries) = std::fs::read_dir(root.join("docs")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "md") {
                files.push(path);
            }
        }
    }

    let mut out = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();

        let mut block: Option<(usize, String, String)> = None;
        for (i, line) in text.lines().enumerate() {
            match &mut block {
                None if line.trim_start().starts_with("```toml") => {
                    let info = line.trim_start().trim_start_matches("```toml").trim();
                    block = Some((i + 1, info.to_string(), String::new()));
                }
                None => {}
                Some((start, info, body)) => {
                    if line.trim_start().starts_with("```") {
                        out.push((
                            name.clone(),
                            *start,
                            std::mem::take(info),
                            std::mem::take(body),
                        ));
                        block = None;
                    } else {
                        body.push_str(line);
                        body.push('\n');
                    }
                }
            }
        }
    }
    out
}

/// The shape `rssa feed rules --from` reads, so the documented example is
/// checked against the same keys the CLI accepts.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default, alias = "rule")]
    rules: Vec<rssa_core::model::ExtractRule>,
}

#[tokio::test]
async fn every_toml_block_in_the_documentation_is_valid_and_real() {
    let blocks = documented_toml_blocks();
    assert!(
        blocks.len() >= 10,
        "expected to find the documentation's TOML blocks, found {} — the \
         scanner is looking at the wrong thing and would pass against anything",
        blocks.len()
    );

    let store = Store::memory().await.expect("in-memory store");
    let registry = registry(store).await;
    let mut failures = Vec::new();

    for (file, line, info, body) in blocks {
        // A rules file is checked against the thing that runs it, not against
        // `Config` — which is the point of the fence's label.
        if info == "rules" {
            match toml::from_str::<RulesFile>(&body) {
                Ok(file_rules) => {
                    if let Err(e) = rssa_plugins::stages::fields::validate(&file_rules.rules) {
                        failures.push(format!("{file}:{line} — {e}"));
                    } else if file_rules.rules.is_empty() {
                        failures.push(format!(
                            "{file}:{line} — a documented rules file with no rules in it"
                        ));
                    }
                }
                Err(e) => failures.push(format!("{file}:{line} — {e}")),
            }
            continue;
        }

        let config: Config = match toml::from_str(&body) {
            Ok(c) => c,
            Err(e) => {
                failures.push(format!("{file}:{line} — {e}"));
                continue;
            }
        };

        // Only sections the block actually WRITES, and only plugins this build
        // has.
        //
        // `Config` fills in defaults for everything a fragment omits, so
        // checking the whole deserialized config would judge every block
        // against settings it never mentioned — a snippet showing `[scheduler]`
        // would be blamed for the default exporter table. And a block showing a
        // third-party plugin (`[exporters.mine]` in the plugin guide) is an
        // example, not a claim about the built-ins.
        // Enabled sections only, here. `[exporters.webhook]` with `enabled =
        // false` and nothing else is how the reference shows a plugin that is
        // off by default, and building it would fail for want of the `url` it
        // does not need. The shipped-template test above deliberately checks
        // disabled sections too, because there the options are spelled out in
        // comments and it uncomments them.
        let mentions = |kind: &str, name: &str| body.contains(&format!("[{kind}.{name}]"));

        for (name, section) in config.downloaders.iter().filter(|(_, s)| s.enabled) {
            if !mentions("downloaders", name) || !registry.has_downloader(name) {
                continue;
            }
            if let Err(e) = registry.downloader(name, &section.plugin_config()) {
                failures.push(format!("{file}:{line} — [downloaders.{name}] {e}"));
            }
        }
        for (name, section) in config.exporters.iter().filter(|(_, s)| s.enabled) {
            if !mentions("exporters", name) || !registry.has_exporter(name) {
                continue;
            }
            if let Err(e) = registry.exporter(name, &section.plugin_config()) {
                failures.push(format!("{file}:{line} — [exporters.{name}] {e}"));
            }
        }
        // A stage name the build does not have is a failure, not something to
        // skip. Skipping it is why `docs/config.md` could show
        // `stages = [… , "topics"]` — a stage removed when topics became plain
        // tags — for as long as it did: the daemon refuses to start on that
        // list, and the guard whose subject is "configuration the docs show
        // that does not work" passed it over in silence.
        if body.contains("[pipeline]") {
            for name in &config.pipeline.stages {
                if !registry.has_stage(name) {
                    failures.push(format!(
                        "{file}:{line} — `{name}` is not a registered stage, so this \
                         pipeline would not start"
                    ));
                }
            }
        }

        for name in &config.pipeline.stages {
            if !mentions("pipeline.options", name) || !registry.has_stage(name) {
                continue;
            }
            if let Err(e) = registry.stage(name, &config.stage_config(name)) {
                failures.push(format!("{file}:{line} — [pipeline.options.{name}] {e}"));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "the documentation shows configuration that does not work:\n\n  {}\n\n\
         These blocks are what a user copies. `docs/config.md` once presented \n\
         a complete configuration file that was not valid TOML at all.",
        failures.join("\n  ")
    );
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
