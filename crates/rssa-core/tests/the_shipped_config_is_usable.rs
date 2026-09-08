//! The config file rssa writes on first run must be one rssa will start on.
//!
//! # The class this retires
//!
//! `config.default.toml` is written verbatim into `/etc/rssa/config.toml` the
//! first time the daemon runs, and it is also the reference documentation for
//! every option. Nothing compiles it. So it can drift from the structs in three
//! ways, and each is silent until somebody hits it:
//!
//! 1. **An uncommented default the daemon refuses to start on.** This has
//!    shipped: a value in the template failed `Config::validate`, so a fresh
//!    install wrote a config and then died on it. The user's first experience
//!    of rssa was a validation error about a file they had never opened.
//! 2. **A key that no longer exists.** `deny_unknown_fields` is on, so a
//!    renamed field turns the shipped template into a hard parse error — for
//!    everyone upgrading, at once.
//! 3. **An option with no documentation.** A field that exists in Rust and
//!    appears nowhere in the template is one nobody can discover. That is the
//!    "declared and never consumed" class from the other end: consumed, and
//!    never declared to the user.
//!
//! All three are text-and-parse questions, which is why this is cheap.

use figment::providers::Format;
use rssa_core::config::{default_config_toml, Config};

/// Uncommented lines only — what the daemon actually reads.
fn live_toml() -> String {
    default_config_toml()
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_template_parses_and_validates() {
    let toml = live_toml();

    // Layered exactly as `Config::load_from` does it: the struct defaults
    // first, the file on top. Parsing the file alone would test a different
    // thing — a template that omits a required key would pass here and fail on
    // a real load, which is backwards.
    let config: Config =
        figment::Figment::from(figment::providers::Serialized::defaults(Config::default()))
            .merge(figment::providers::Toml::string(&toml))
            .extract()
            .expect(
                "the shipped config.default.toml must parse into `Config`. \
         `deny_unknown_fields` is on, so a renamed field makes this file a hard \
         parse error for everyone upgrading — the template is not documentation \
         that can lag behind.",
            );

    config.validate().expect(
        "the shipped config.default.toml must also PASS validation. It is \
         written verbatim on first run, so a template that fails here is a \
         fresh install that writes a config file and then refuses to start on \
         it — with the user looking at a validation error about a file they \
         have never opened.",
    );
}

#[test]
fn the_template_is_the_shipped_defaults_and_not_a_second_opinion() {
    // Every uncommented value must produce the same config the struct defaults
    // do. A template that quietly sets something different is a second source
    // of truth: the documented default and the compiled one disagree, and which
    // one applies depends on whether the file exists.
    let toml = live_toml();
    let from_template: Config =
        figment::Figment::from(figment::providers::Serialized::defaults(Config::default()))
            .merge(figment::providers::Toml::string(&toml))
            .extract()
            .expect("parsed above");

    let compiled = Config::default();

    assert_eq!(
        serde_json::to_value(&from_template).expect("serialising"),
        serde_json::to_value(&compiled).expect("serialising"),
        "the uncommented lines of config.default.toml produce a different \
         configuration from `Config::default()`. Either the template is setting \
         something it should leave commented out, or a default changed in Rust \
         and the file was not updated — and then `rssa server --check` prints \
         one answer on a fresh install and another on a machine with no config \
         file."
    );
}

#[test]
fn every_configurable_section_appears_in_the_template() {
    // Section-level rather than field-level on purpose. A field-by-field check
    // would need reflection the language does not give, and would fail on
    // fields deliberately left out — but a whole SECTION missing means a
    // feature that cannot be configured by anyone who has not read the source.
    let template = default_config_toml();

    let sections = [
        "[server]",
        "[database]",
        "[scheduler]",
        "[http]",
        "[engine]",
        "[pipeline]",
        "[retention]",
        "[log]",
        "[websub]",
        "[seed]",
        "[downloaders",
        "[exporters",
    ];

    let missing: Vec<&str> = sections
        .iter()
        .copied()
        .filter(|s| !template.contains(s))
        .collect();

    assert!(
        missing.is_empty(),
        "these sections exist in `Config` and are not mentioned in \
         config.default.toml:\n\n  {}\n\n\
         The template is the only place most people will ever read about an \
         option. A section that is not in it is a feature nobody can find.",
        missing.join("\n  ")
    );
}

#[test]
fn the_template_carries_no_key_the_config_would_refuse() {
    // The commented lines matter too: they are what a user uncomments, and
    // `deny_unknown_fields` turns a stale one into a startup failure the moment
    // they do. Every `# key = value` under a section is tried for real.
    let template = default_config_toml();

    let mut section = String::new();
    let mut failures = Vec::new();

    for line in template.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed.to_string();
            continue;
        }
        // A commented assignment, e.g. `# lease = "10d"`. Skipped when it is
        // prose that happens to contain an `=`.
        let Some(rest) = trimmed.strip_prefix("# ") else {
            continue;
        };
        let Some((key, value)) = rest.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || value.trim().is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            continue;
        }

        let candidate = format!("{section}\n{key} = {}", value.trim());
        let parsed: Result<Config, _> =
            figment::Figment::from(figment::providers::Serialized::defaults(Config::default()))
                .merge(figment::providers::Toml::string(&candidate))
                .extract();

        if let Err(e) = parsed {
            let message = e.to_string();
            // Only unknown-key failures. A commented example with a
            // placeholder value ("https://example.com/hook") may legitimately
            // fail validation or type-check against a stricter type, and this
            // test is about the KEY existing.
            if message.contains("unknown field") {
                failures.push(format!("{section} {key}: {message}"));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "these commented examples name keys `Config` does not have:\n\n  {}\n\n\
         `deny_unknown_fields` is on, so uncommenting one of these does not \
         produce a warning — the daemon refuses to start, and the line came \
         from the file rssa wrote itself.",
        failures.join("\n  ")
    );
}
