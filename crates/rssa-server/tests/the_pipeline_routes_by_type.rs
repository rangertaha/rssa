//! Each stage is handed the object types it declared, and the rest are kept.
//!
//! # What this pins
//!
//! `stages_are_scoped_to_a_type.rs` in `rssa-plugins` asserts that each stage
//! DECLARES a scope. This asserts the pipeline honours it — which is the half
//! that changes what happens to an object.
//!
//! Two properties, and both matter:
//!
//! - A stage never sees a type it did not ask for. Its property names are then
//!   true of everything it is given, which is what makes naming them honest
//!   rather than an assumption about whatever turns up.
//! - An object no stage handles still comes out the other side. It is storage
//!   for a type nobody has written a stage for, and dropping it would be a
//!   silent data loss dressed up as a design.

use async_trait::async_trait;
use rssa_core::model::{Object, UriId};
use rssa_core::plugin::{Batch, PipeCtx, PluginKind, PluginMeta, Stage};
use rssa_server::engine::pipeline::Pipeline;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A stage that records every object kind it is handed, and tags them.
struct Spy {
    meta: &'static PluginMeta,
    scope: &'static [&'static str],
    seen: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Stage for Spy {
    fn meta(&self) -> &'static PluginMeta {
        self.meta
    }

    fn types(&self) -> &'static [&'static str] {
        self.scope
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> rssa_core::Result<Batch> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut seen = self.seen.lock().expect("not poisoned");
        for object in &mut batch.objects {
            seen.push(object.kind.clone());
            object.set_text("touched_by", self.meta.name);
        }
        Ok(batch)
    }
}

static ARTICLE_ONLY: PluginMeta = PluginMeta {
    name: "article-only",
    kind: PluginKind::Stage,
    version: "0",
    description: "",
};

static EVERY_TYPE: PluginMeta = PluginMeta {
    name: "every-type",
    kind: PluginKind::Stage,
    version: "0",
    description: "",
};

fn object(kind: &str) -> Object {
    Object::empty(kind)
}

fn batch(objects: Vec<Object>) -> Batch {
    Batch {
        run_id: uuid::Uuid::nil(),
        uri: UriId::new("u"),
        domain: rssa_core::model::DomainId::new("d"),
        objects,
        stats: Default::default(),
        partial_error: None,
        markup: Default::default(),
    }
}

struct Harness {
    pipeline: Pipeline,
    scoped_saw: Arc<Mutex<Vec<String>>>,
    open_saw: Arc<Mutex<Vec<String>>>,
    scoped_calls: Arc<AtomicUsize>,
}

fn harness() -> Harness {
    let scoped_saw = Arc::new(Mutex::new(Vec::new()));
    let open_saw = Arc::new(Mutex::new(Vec::new()));
    let scoped_calls = Arc::new(AtomicUsize::new(0));

    let stages: Vec<Arc<dyn Stage>> = vec![
        Arc::new(Spy {
            meta: &ARTICLE_ONLY,
            scope: &["article"],
            seen: scoped_saw.clone(),
            calls: scoped_calls.clone(),
        }),
        Arc::new(Spy {
            meta: &EVERY_TYPE,
            scope: &[],
            seen: open_saw.clone(),
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    ];

    Harness {
        pipeline: Pipeline::new(
            stages,
            rssa_plugins::http::build(&rssa_core::config::HttpConfig::default()).expect("a client"),
        ),
        scoped_saw,
        open_saw,
        scoped_calls,
    }
}

#[tokio::test]
async fn a_scoped_stage_is_handed_only_its_own_type() {
    let h = harness();
    let out = h
        .pipeline
        .process(
            batch(vec![object("article"), object("person"), object("article")]),
            Default::default(),
        )
        .await
        .expect("the pipeline runs");

    assert_eq!(
        *h.scoped_saw.lock().expect("not poisoned"),
        vec!["article", "article"],
        "a stage that declares `article` must never be handed a `person` — \
         its property names are only true of an article"
    );
    assert_eq!(
        h.open_saw.lock().expect("not poisoned").len(),
        3,
        "a stage that declares no scope still sees everything"
    );
    assert_eq!(out.objects.len(), 3, "nothing is lost by the split");
}

#[tokio::test]
async fn an_object_no_stage_handles_still_comes_out() {
    // A `person` with no stage written for it is storage, not a failure. It
    // must reach the exporters unprocessed rather than being dropped on the
    // way — which is the difference between "no stage handled this" and "this
    // article silently vanished".
    let h = harness();
    let out = h
        .pipeline
        .process(batch(vec![object("person")]), Default::default())
        .await
        .expect("the pipeline runs");

    assert_eq!(out.objects.len(), 1);
    assert_eq!(out.objects[0].kind, "person");
    assert!(
        h.scoped_saw.lock().expect("not poisoned").is_empty(),
        "the article stage saw nothing"
    );
    assert_eq!(
        h.scoped_calls.load(Ordering::SeqCst),
        0,
        "and was not even called: a stage with nothing of its type to do is \
         skipped rather than handed an empty batch it would have to recognise"
    );
    assert_eq!(
        out.objects[0].text("touched_by"),
        Some("every-type"),
        "the unscoped stage still processed it"
    );
}

#[tokio::test]
async fn the_objects_a_stage_dropped_do_not_take_the_others_with_them() {
    // A stage may legitimately remove its own objects — `language` does, and
    // `normalize` drops one with no title — and the ones it never saw must be
    // unaffected.
    struct DropsEverything;
    #[async_trait]
    impl Stage for DropsEverything {
        fn meta(&self) -> &'static PluginMeta {
            &ARTICLE_ONLY
        }
        fn types(&self) -> &'static [&'static str] {
            &["article"]
        }
        async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> rssa_core::Result<Batch> {
            batch.objects.clear();
            Ok(batch)
        }
    }

    let pipeline = Pipeline::new(
        vec![Arc::new(DropsEverything) as Arc<dyn Stage>],
        rssa_plugins::http::build(&rssa_core::config::HttpConfig::default()).expect("a client"),
    );
    let out = pipeline
        .process(
            batch(vec![object("article"), object("person")]),
            Default::default(),
        )
        .await
        .expect("the pipeline runs");

    assert_eq!(out.objects.len(), 1, "only the article was dropped");
    assert_eq!(out.objects[0].kind, "person");
}

#[tokio::test]
async fn a_mixed_batch_keeps_its_order() {
    // The objects a stage never saw go back where they were, not on the end.
    // Today every batch is single-type so this cannot bite; the first mixed
    // batch anybody produces is when a silent reordering would appear, and by
    // then nothing would connect it to this split.
    let h = harness();
    let out = h
        .pipeline
        .process(
            batch(vec![
                object("person"),
                object("article"),
                object("person"),
                object("article"),
            ]),
            Default::default(),
        )
        .await
        .expect("the pipeline runs");

    let kinds: Vec<&str> = out.objects.iter().map(|o| o.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["person", "article", "person", "article"],
        "the batch comes out in the order it went in"
    );
}
