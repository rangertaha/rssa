//! The shared rulesets: every file is reachable, and every rule is valid.
//!
//! # The class this retires
//!
//! `include_str!` takes a literal path, so `rssa-data` lists its rulesets in a
//! table — `RULESETS` — and a new `rulesets/*.toml` has to be added to it by
//! hand. That is correctness-by-remembering, and it fails in the quiet
//! direction: the file is there, it is in the diff, it is reviewed and merged,
//! and it does not exist at runtime. Nothing errors. Sites naming it get their
//! rules from nowhere.
//!
//! The invariant cannot be made unrepresentable without a build script, so it
//! gets the fallback: a test that walks the directory and fails the build when
//! the table and the directory disagree.
//!
//! # And that the rules themselves hold up
//!
//! A ruleset in a file must pass exactly the validation a ruleset written over
//! the API passes. Otherwise the file is a way around the validator, and the
//! first thing to go through it is the ruleset every site in the world uses.

use rssa_plugins::stages::fields::validate;

#[test]
fn every_ruleset_file_is_in_the_table() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .join("rssa-data/rulesets");

    let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .map(|p| {
            p.file_stem()
                .expect("a .toml has a stem")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    on_disk.sort();

    let mut in_table: Vec<String> = rssa_data::ruleset_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    in_table.sort();

    assert!(
        !on_disk.is_empty(),
        "no ruleset files in {} — the check would pass vacuously",
        dir.display()
    );
    assert_eq!(
        on_disk, in_table,
        "the ruleset files and `RULESETS` in crates/rssa-data/src/lib.rs \
         disagree.\n\nA file that is not in the table does not exist at \
         runtime: no error, no warning, and every site naming it silently gets \
         no rules from it. Add an `include_str!` line for it."
    );
}

#[test]
fn every_shipped_ruleset_is_valid() {
    for name in rssa_data::ruleset_names() {
        let set = rssa_data::ruleset(name).expect("named by the table");
        assert_eq!(
            set.name, name,
            "rulesets/{name}.toml calls itself `{}`. The file name is what \
             sites refer to, so a disagreement means a site names one thing and \
             gets another.",
            set.name
        );
        assert!(
            !set.rules.is_empty(),
            "rulesets/{name}.toml has no rules in it"
        );
        validate(&set.rules)
            .unwrap_or_else(|e| panic!("rulesets/{name}.toml would be rejected by the API: {e}"));
    }
}

#[test]
fn the_microdata_ruleset_is_the_one_every_site_gets() {
    // Named directly, rather than "whatever the table's first entry is". It is
    // applied to every page rssa fetches — `apply_rules` reaches for it by name
    // — so it going missing is not a missing ruleset, it is extraction across
    // sixteen thousand sites quietly returning nothing.
    let set = rssa_data::ruleset("microdata")
        .expect("`microdata` is the floor under every site and must ship");

    for field in ["title", "summary", "author", "url", "lang", "published_at"] {
        assert!(
            set.rules.iter().any(|r| r.field.as_deref() == Some(field)),
            "the microdata ruleset has no rule for `{field}`, so a site with no \
             curation of its own can never fill it"
        );
    }

    // Every author rule that reads a meta tag refuses a URL. `article:author`
    // is SPECIFIED as a profile URL and publishers honour that literally — BBC
    // puts a Facebook page in it — so without this the default byline for a
    // large slice of the web is a link.
    for rule in set
        .rules
        .iter()
        .filter(|r| r.field.as_deref() == Some("author"))
        .filter(|r| r.kind == rssa_core::model::RuleKind::Attr)
    {
        assert!(
            rule.validation.is_some(),
            "the author rule `{}` has no validation pattern, so a profile URL \
             would be stored as a byline",
            rule.value
        );
    }
}
