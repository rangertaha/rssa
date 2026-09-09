//! A stage sees the object types it declared, and no others.
//!
//! # The failure this is written against
//!
//! A stage acts on properties: `normalize` cleans `content`, `language` writes
//! `lang`, `extract` fetches `url`. Those names are true of an `article` and of
//! nothing else in particular — a `person` an agent declares calls its body
//! something else entirely.
//!
//! Handed a `person`, every one of those stages looked for a property that was
//! not there, did nothing, and said nothing. A type could be declared, stored
//! and queried while the whole pipeline stepped over it in silence, which is
//! precisely the failure shape the entity model was supposed to remove.
//!
//! The fix is not to make the stages guess. It is to let a stage state what it
//! processes, so its property names are TRUE of everything it is given, and so
//! the objects it will not touch are known rather than lost among the ones it
//! will.

use rssa_core::model::Object;
use rssa_core::plugin::Stage;

fn article_stages() -> Vec<Box<dyn Stage>> {
    use rssa_plugins::stages::*;
    vec![
        Box::new(normalize::Normalize::new(Default::default())),
        Box::new(language::Language::new(Default::default())),
        Box::new(fingerprint::Fingerprint::new(Default::default())),
        Box::new(extract::Extract::new(Default::default())),
    ]
}

#[test]
fn a_stage_that_reads_an_articles_properties_says_so() {
    for stage in article_stages() {
        let name = stage.meta().name;
        assert!(
            stage.handles("article"),
            "`{name}` reads an article's properties and must accept articles"
        );
        assert!(
            !stage.handles("person"),
            "`{name}` names `content`/`url`/`lang` — properties an `article` \
             has and a `person` does not. Accepting a person means looking for \
             a property that is not there and doing nothing about it, which is \
             the silence this scoping exists to end"
        );
        assert!(
            !stage.types().is_empty(),
            "`{name}` must declare its scope rather than defaulting to every type"
        );
    }
}

#[tokio::test]
async fn a_stage_that_reads_no_property_may_take_every_type() {
    // The other half, so the scoping is a statement about what a stage reads
    // rather than a habit of writing `["article"]` everywhere. `dedupe`
    // compares `key`, which every object has, and asks the store what it
    // already holds — no property is named, so no type is assumed.
    use rssa_core::plugin::StageFactory;
    let store = rssa_store::Store::memory().await.expect("a store");
    let dedupe = rssa_plugins::stages::dedupe::DedupeFactory::new(store)
        .build(&Default::default())
        .expect("building dedupe");
    assert!(dedupe.types().is_empty());
    assert!(dedupe.handles("article"));
    assert!(dedupe.handles("person"));
    assert!(
        dedupe.handles("a-type-nobody-has-declared-yet"),
        "a stage that reads no property works on a type that does not exist yet"
    );
}

#[test]
fn handles_is_the_declaration_and_nothing_else() {
    // `handles` is what the pipeline routes on, so it must follow `types`
    // exactly — an override that drifted from the declaration would put the
    // routing and the documentation in disagreement.
    struct Scoped;
    #[async_trait::async_trait]
    impl Stage for Scoped {
        fn meta(&self) -> &'static rssa_core::plugin::PluginMeta {
            static M: rssa_core::plugin::PluginMeta = rssa_core::plugin::PluginMeta {
                name: "scoped",
                kind: rssa_core::plugin::PluginKind::Stage,
                version: "0",
                description: "",
            };
            &M
        }
        fn types(&self) -> &'static [&'static str] {
            &["person", "organization"]
        }
        async fn process(
            &self,
            _ctx: &rssa_core::plugin::PipeCtx,
            batch: rssa_core::plugin::Batch,
        ) -> rssa_core::Result<rssa_core::plugin::Batch> {
            Ok(batch)
        }
    }

    let stage = Scoped;
    assert!(stage.handles("person"));
    assert!(stage.handles("organization"));
    assert!(!stage.handles("article"));
}

/// A `person`, whose properties are named nothing like an article's.
#[allow(dead_code)]
fn person() -> Object {
    let mut object = Object::empty("person");
    object.set_text("full_name", "Ada Lovelace");
    object.set_text("homepage", "https://example.com/people/ada");
    object
}
