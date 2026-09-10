//! Every curated site's rules, applied to that site's own recorded pages.
//!
//! # Why the test is data
//!
//! There is one test function here and it will still be one when there are two
//! hundred sites. Adding a site is adding a directory —
//! `crates/rssa-data/sites/<host>/` with a `site.toml` and a recording — and it
//! is covered the moment it exists. Nobody has to remember to write the test,
//! which is the thing that always gets forgotten and never fails when it is.
//!
//! That is also what makes the layout worth having. Analysing a site means
//! fetching a page, seeing what the shipped defaults already get, writing rules
//! for what they miss, saving the page that proves it, and writing down what
//! should come out — and every one of those touches one directory. Rules in a
//! database, fixtures in a shared folder and expectations in a test file is the
//! same work spread over three places, none of which can be read beside the
//! others.
//!
//! # What it asserts
//!
//! Exactly what the pipeline does: the site's rules first, overwriting, then
//! the shipped `microdata` ruleset, filling only what is still unset. So a
//! passing expectation means the property really would come out of a crawl —
//! not that a selector matched something somewhere.
//!
//! Three kinds of expectation, and the third is the one people leave out:
//!
//! - `expect` — the value, exactly.
//! - `expect_contains` — a distinctive substring, for `content`.
//! - `expect_absent` — the property must NOT be set. A rule that fires on a
//!   page with nothing to find is how a placeholder, a share prompt or a site
//!   name becomes an article's byline, and no positive assertion catches it.
//!
//! # Recordings go stale, and that is the point
//!
//! A site redesigns and its rules stop working. Today that is invisible: the
//! crawl keeps succeeding and the objects quietly lose a property. Here it is a
//! failing test naming the site, the rule and the date the page was recorded.
//! Re-record, re-check the expectations, and the diff shows what the publisher
//! changed.

use rssa_core::model::{DomainId, Event, UriId};
use rssa_plugins::stages::fields::{apply_rules, validate};

/// The recorded page for a fixture.
fn recorded(host: &str, file: &str) -> String {
    let path = rssa_data::sites_dir()
        .join(host)
        .join("fixtures")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}\nEvery fixture named in a site.toml must be a file in that \
             site's fixtures/ directory.",
            path.display()
        )
    })
}

#[test]
fn every_curated_site_extracts_what_it_says_it_does() {
    let sites = rssa_data::sites();
    assert!(
        !sites.is_empty(),
        "no curated sites at all — this test would pass no matter what was in \
         crates/rssa-data/sites/"
    );

    let mut fixtures = 0usize;
    let mut failures: Vec<String> = Vec::new();

    for site in &sites {
        let rules = match site.all_rules() {
            Ok(rules) => rules,
            Err(e) => {
                failures.push(e);
                continue;
            }
        };

        // The same validation the API applies to a rule written over the wire.
        // A curated rule that would be rejected as a PATCH must not be shipped
        // in a file, or the file is a way around the validator.
        if let Err(e) = validate(&rules) {
            failures.push(format!("{}: {e}", site.host));
            continue;
        }

        for fixture in &site.fixtures {
            fixtures += 1;
            let document = recorded(&site.host, &fixture.file);
            let mut object = Event::new(UriId::new("u"), DomainId::new("d"), chrono::Utc::now());
            // Lists collect: the fixtures expect categories to be one.
            object
                .extra
                .insert("categories".into(), serde_json::Value::Array(Vec::new()));
            apply_rules(&rules, &document, &mut object);
            let text = |property: &str| rssa_plugins::stages::fields::field_text(&object, property);

            let where_ = format!(
                "{}/{} (recorded {}, from {})",
                site.host, fixture.file, fixture.recorded, fixture.url
            );

            for (property, expected) in &fixture.expect {
                match text(property).as_deref() {
                    Some(actual) if actual == expected => {}
                    Some(actual) => failures.push(format!(
                        "{where_}\n    {property} is `{actual}`\n    expected  `{expected}`"
                    )),
                    None => failures.push(format!(
                        "{where_}\n    {property} was not set at all\n    expected  `{expected}`"
                    )),
                }
            }

            for (property, expected) in &fixture.expect_list {
                let actual: Vec<String> = match object.extra.get(property.as_str()) {
                    Some(serde_json::Value::Array(values)) => values
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect(),
                    Some(other) => {
                        failures.push(format!("{where_}\n    {property} is {other:?}, not a list"));
                        continue;
                    }
                    None => Vec::new(),
                };
                for value in expected {
                    if !actual.contains(value) {
                        failures.push(format!(
                            "{where_}\n    {property} is {actual:?}\n    and does \
                             not contain `{value}`"
                        ));
                    }
                }
            }

            for (property, needle) in &fixture.expect_contains {
                match text(property).as_deref() {
                    Some(actual) if actual.contains(needle.as_str()) => {}
                    Some(_) => failures.push(format!(
                        "{where_}\n    {property} does not contain `{needle}`"
                    )),
                    None => failures.push(format!(
                        "{where_}\n    {property} was not set at all; it should \
                         contain `{needle}`"
                    )),
                }
            }

            for property in &fixture.expect_absent {
                if let Some(actual) = text(property) {
                    failures.push(format!(
                        "{where_}\n    {property} is `{actual}` and should be \
                         absent — a rule fired on a page with nothing to find"
                    ));
                }
            }
        }
    }

    assert!(
        fixtures > 0,
        "the curated sites declare no fixtures between them, so nothing was \
         actually extracted"
    );

    assert!(
        failures.is_empty(),
        "{} problem(s) across {} curated site(s) and {fixtures} recorded \
         page(s).\n\nEither a rule is wrong, or the publisher changed the page \
         since it was recorded — re-fetch it, compare, and update the rule or \
         the expectation.\n\n{}",
        failures.len(),
        sites.len(),
        failures.join("\n\n")
    );
}
