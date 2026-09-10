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
        "[items]",
        "[pipeline]",
        "[retention]",
        "[log]",
        "[websub]",
        "[seed]",
        "[classifier]",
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
        // A commented header — `# [pipeline.options.extract]` — opens a section
        // as surely as a live one: it is what the user uncomments, together
        // with the keys beneath it. Reading only live headers attributed those
        // keys to the enclosing section and reported every one as unknown.
        let header = trimmed.trim_start_matches('#').trim();
        if header.starts_with('[') && header.ends_with(']') {
            section = header.to_string();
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

#[test]
fn the_job_budget_can_hold_more_than_one_request() {
    // THE INVERSION THIS PREVENTS, and it shipped.
    //
    // One fetch job is several SEQUENTIAL requests: a `robots.txt` lookup on a
    // cold host, then the document, plus one per redirect. The job budget was
    // 30 seconds against a 20-second HTTP timeout, so two of them could not
    // both finish — the job was abandoned, reported as transient, and charged
    // to the PUBLISHER's backoff curve.
    //
    // That is the worst shape a bug can have here: a site answering every
    // request correctly, in ten seconds each, is marked failing and
    // progressively stopped being polled, for a choice we made. Nothing in the
    // logs points at the config.
    let compiled = Config::default();
    assert!(
        compiled.scheduler.timeout >= compiled.http.timeout * 2,
        "scheduler.timeout is {:?} and http.timeout is {:?}. A cold host costs \
         a robots lookup and then the document before anything is parsed.",
        compiled.scheduler.timeout,
        compiled.http.timeout
    );
}

#[test]
fn an_inverted_timeout_is_refused_at_startup() {
    // Refused rather than warned about: the failure it produces is a publisher
    // being blamed for our arithmetic, which nobody would think to look for.
    let mut config = Config::default();
    config.scheduler.timeout = config.http.timeout;

    let err = config
        .validate()
        .expect_err("a job budget smaller than two requests must be refused");
    let message = err.to_string();
    assert!(
        message.contains("scheduler.timeout") && message.contains("http.timeout"),
        "the message must name both, since the fix is a relationship between \
         them rather than a value: {message}"
    );
    assert!(
        message.contains("charges them to the publisher"),
        "and say what actually goes wrong, because the symptom — a healthy \
         site slowly going quiet — points nowhere near the config: {message}"
    );
}

#[test]
fn the_two_per_host_limits_are_both_present_and_distinct() {
    // They count different things and removing either reintroduces a real bug:
    // the scheduler's is admission (taken before the global permit, so a busy
    // publisher cannot hold every global slot while queuing), and the HTTP
    // one is what a publisher's server actually feels.
    //
    // Pinned because they look like duplicates, and the obvious tidy-up is to
    // delete one.
    let config = Config::default();
    assert!(config.scheduler.per_host_concurrent >= 1);
    assert!(config.http.per_host_requests >= 1);

    let mut broken = Config::default();
    broken.http.per_host_requests = 0;
    assert!(
        broken.validate().is_err(),
        "zero is not `unlimited` here, it is a permit nobody can ever take — a \
         mistake that presents as a hang"
    );
}

#[test]
fn every_option_appears_in_the_template() {
    // FIELD-level, where `every_configurable_section_appears_in_the_template`
    // is section-level. That test says a field-by-field check "would need
    // reflection the language does not give" — true of reflection, and this
    // file's other tests show the way round it: read the source as text, which
    // is what the template is anyway.
    //
    // The gap was not hypothetical. Two options shipped invisible — the
    // `[http.cache]` disk tier, which turns an unbounded directory of every
    // fetched page on or off, and `http.user_agents`, which changes what every
    // publisher is told rssa is. Both sat inside sections the section-level
    // test was happily finding.
    //
    // Serialising `Config::default()` would have missed both: each carries
    // `skip_serializing_if`, so an empty one serialises to nothing at all, and
    // the fields most easily forgotten are exactly the optional ones. Reading
    // the struct definitions catches a field whatever its serde attributes say.
    let source = include_str!("../src/config.rs");
    let template = default_config_toml();

    let mut fields: Vec<(String, String)> = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;

    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("pub struct ") {
            if let Some(name) = rest.split_whitespace().next() {
                if name.ends_with("Config") {
                    current = name.trim_end_matches(" {").to_string();
                    depth = 1;
                    continue;
                }
            }
        }
        if current.is_empty() {
            continue;
        }
        // Only the struct's own fields, not the bodies of anything nested.
        depth += trimmed.matches('{').count();
        depth -= trimmed.matches('}').count().min(depth);
        if depth == 0 {
            current.clear();
            continue;
        }
        if depth != 1 {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("pub ") else {
            continue;
        };
        let Some((name, _)) = rest.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            && !name.is_empty()
        {
            fields.push((current.clone(), name.to_string()));
        }
    }

    assert!(
        fields.len() > 40,
        "the field scan found only {} fields, so it is not reading the structs \
         it thinks it is and would pass vacuously",
        fields.len()
    );

    let mentions = |name: &str| {
        template.lines().any(|line| {
            // `# ` and also `#     ` — the template indents an example inside
            // a comment block, and that is still documentation.
            let l = line.trim().trim_start_matches('#').trim();
            // A key assignment, or a section header for a nested config.
            l.starts_with(&format!("{name} ="))
                || l.starts_with(&format!("{name}="))
                || l.starts_with(&format!("[{name}]"))
                || l.starts_with(&format!("[{name}."))
                || l.contains(&format!(".{name}]"))
                || l.contains(&format!(".{name}."))
        })
    };

    let missing: Vec<String> = fields
        .iter()
        .filter(|(_, name)| !mentions(name))
        .map(|(owner, name)| format!("{owner}::{name}"))
        .collect();

    assert!(
        missing.is_empty(),
        "these options exist in `Config` and are named nowhere in \
         config.default.toml:\n\n  {}\n\n\
         The template is written verbatim into the user's config on first run \
         and is the only place most people will ever read about an option. A \
         field that is not in it is one nobody can discover — and the two that \
         prompted this test both changed what rssa does to other people's \
         servers.",
        missing.join("\n  ")
    );
}
