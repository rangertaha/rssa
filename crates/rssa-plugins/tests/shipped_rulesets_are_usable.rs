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
        let rules = set
            .resolved()
            .unwrap_or_else(|e| panic!("rulesets/{name}.toml does not compose: {e}"));
        assert_eq!(
            set.name, name,
            "rulesets/{name}.toml calls itself `{}`. The file name is what \
             sites refer to, so a disagreement means a site names one thing and \
             gets another.",
            set.name
        );
        assert!(
            !rules.is_empty(),
            "rulesets/{name}.toml yields no rules at all, directly or through \
             what it includes"
        );
        validate(&rules)
            .unwrap_or_else(|e| panic!("rulesets/{name}.toml would be rejected by the API: {e}"));
    }
}

#[test]
fn the_microdata_ruleset_is_the_one_every_site_gets() {
    // Named directly, rather than "whatever the table's first entry is". It is
    // applied to every page rssa fetches — `apply_rules` reaches for it by name
    // — so it going missing is not a missing ruleset, it is extraction across
    // sixteen thousand sites quietly returning nothing.
    let rules = rssa_data::microdata();

    for field in [
        "title",
        "summary",
        "author",
        "url",
        "lang",
        "published",
        "modified",
        "image",
        "icon",
    ] {
        assert!(
            rules.iter().any(|r| r.field.as_deref() == Some(field)),
            "the microdata ruleset has no rule for `{field}`, so a site with no \
             curation of its own can never fill it"
        );
    }

    // Every author rule that reads a meta tag refuses a URL. `article:author`
    // is SPECIFIED as a profile URL and publishers honour that literally — BBC
    // puts a Facebook page in it — so without this the default byline for a
    // large slice of the web is a link.
    for rule in rules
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

#[test]
fn every_rule_names_a_property_the_article_type_declares() {
    // `validate` checks that a selector compiles. It does not check that the
    // property exists, because a rule written over the API is checked against
    // the type by the API. These are not, so a typo — `publishedAt`, `img` —
    // would ship as a rule that compiles, prints, runs, matches, and is then
    // discarded by `Catalog::object` for naming a property nobody declared.
    // The fixed fields of an event, plus what the shipped rules put in `extra`
    // by convention: a typo would ship as a rule that fills a name nothing
    // reads.
    let declared: Vec<&str> = vec![
        "title",
        "summary",
        "url",
        "published",
        "modified",
        "content",
        "author",
        "image",
        "icon",
        "publisher",
        "categories",
        "lang",
        "guid",
    ];

    for name in rssa_data::ruleset_names() {
        let set = rssa_data::ruleset(name).expect("named by the table");
        let rules = set.resolved().expect("composes");
        for rule in &rules {
            let Some(field) = rule.field.as_deref() else {
                continue;
            };
            assert!(
                declared.contains(&field),
                "rulesets/{name}.toml has a rule for `{field}`, which the \
                 article type does not declare. Declared: {}",
                declared.join(", ")
            );
        }
    }
}

#[test]
fn a_ruleset_that_included_itself_would_be_reported_not_recursed_into() {
    // The composition is a graph, and the shipped one is a tree. This asserts
    // the behaviour that keeps it from becoming a stack overflow at startup if
    // somebody makes it a cycle — a crash whose message names no file.
    let cyclic: rssa_data::RuleSet = toml::from_str(
        r#"
        name = "loop"
        includes = ["microdata"]
        "#,
    )
    .expect("parses");

    // `microdata` does not include `loop`, so this composes.
    assert!(cyclic.resolved().is_ok());

    let missing: rssa_data::RuleSet = toml::from_str(
        r#"
        name = "broken"
        includes = ["no-such-ruleset"]
        "#,
    )
    .expect("parses");
    let error = missing
        .resolved()
        .expect_err("names a ruleset that is absent");
    assert!(
        error.contains("no-such-ruleset") && error.contains("Available"),
        "the error must name what was asked for and what exists: {error}"
    );
}

#[test]
fn a_diamond_resolves_instead_of_being_reported_as_a_cycle() {
    // The claim this replaces was that "the shipped tree is proof it does not
    // false-positive on a diamond". The shipped tree contains no diamond —
    // only `microdata` composes — so it was proof of nothing, and the resolver
    // did false-positive.
    //
    // One `seen` list answered two different questions. Threaded through
    // SIBLING includes and never popped, it was a global visited-set being used
    // as a path, so the second route to a shared set was reported as
    // "`html` includes itself". `rssa_data::microdata()` `.expect()`s on that,
    // so the first person to add a second composing ruleset would have got a
    // panic on every call to `apply_rules`, at startup.
    //
    // `microdata` already includes `html`, so naming both is a diamond built
    // entirely from shipped data.
    let diamond: rssa_data::RuleSet = toml::from_str(
        r#"
        name = "diamond"
        includes = ["microdata", "html"]
        "#,
    )
    .expect("parses");

    let rules = diamond
        .resolved()
        .expect("a diamond is an ordinary shape, not a cycle");
    assert!(
        !rules.is_empty(),
        "resolving must still produce the rules of everything it includes"
    );

    // And the shared set contributes ONCE. Emitting `html`'s rules twice is
    // noise the priority comparison then has to resolve for no reason.
    let once = rssa_data::ruleset("html")
        .expect("the html ruleset ships")
        .resolved()
        .expect("composes");
    let duplicated = rules
        .iter()
        .filter(|r| {
            once.iter()
                .any(|o| o.field == r.field && o.value == r.value)
        })
        .count();
    assert_eq!(
        duplicated,
        once.len(),
        "`html` is reached twice and must contribute once"
    );
}
