//! Nothing writes an object or an edge except through the catalog.
//!
//! # The guarantee, and why it is not a comment
//!
//! `Objects::insert` takes a `TypedObject` and `Links::relate` takes a
//! `ValidEdge`. Those two types have exactly one constructor each —
//! `Catalog::object` and `Catalog::edge` — so "an object carrying a property
//! its type never declared" and "an edge between kinds the relationship
//! forbids" cannot be *written down*, let alone stored.
//!
//! That holds only as long as those two functions are the sole path to the
//! tables. One `CREATE object SET …` or `RELATE $a->link->$b` somewhere else in
//! the store routes around the whole design, and it would look completely
//! ordinary in review — it is the same SQL the legitimate path issues. The
//! database cannot help: SurrealDB can say "an object" because objects are one
//! table, but not "an object whose kind is `person`", because kinds are rows.
//!
//! So the check is a source scan, in the style of `one_http_stack.rs`. It costs
//! nothing and it is the only thing standing between a sole-constructor
//! guarantee and a convention.
//!
//! Not a lint about naming: the failure it prevents is an object in the
//! database that no type describes, found months later by a reader that cannot
//! render it.

use std::path::{Path, PathBuf};

fn store_src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// Every `.rs` file under the store's `src/`, as (path relative to src, text).
fn sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir)
            .expect("a readable directory")
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let name = path
                    .strip_prefix(root)
                    .expect("under src")
                    .to_string_lossy()
                    .to_string();
                out.push((name, std::fs::read_to_string(&path).expect("readable")));
            }
        }
    }
    let mut out = Vec::new();
    walk(&store_src(), &store_src(), &mut out);
    out
}

/// SQL only, with comments stripped.
///
/// The modules that *may* write these tables explain at length why nobody else
/// may, and those explanations quote the very statements being searched for. A
/// scanner that reads comments finds the prose and reports the file that is
/// doing the right thing.
fn code(source: &str) -> String {
    source
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn only_the_objects_repository_writes_the_object_table() {
    /// The one file allowed to issue these statements.
    const DOOR: &str = "repo/objects.rs";

    let mut trespassers = Vec::new();
    let mut door_found = false;

    for (name, source) in sources() {
        let sql = code(&source);
        let writes = ["CREATE object", "UPSERT object", "UPDATE object"]
            .iter()
            .any(|s| sql.contains(s));

        if name.replace('\\', "/") == DOOR {
            door_found = true;
            continue;
        }
        if writes {
            trespassers.push(name);
        }
    }

    assert!(
        door_found,
        "{DOOR} was not found — this test is scanning the wrong tree and would \
         pass against anything"
    );
    assert!(
        trespassers.is_empty(),
        "these files write the `object` table directly, bypassing \
         `Catalog::object`:\n\n  {}\n\n\
         `Objects::insert` takes a `TypedObject`, which only the catalog can \
         build, so an object no type describes cannot be constructed. A raw \
         CREATE re-opens that door, and the row it writes looks exactly like \
         every other row until something tries to render it.",
        trespassers.join("\n  ")
    );
}

#[test]
fn only_the_links_repository_relates_objects() {
    const DOOR: &str = "repo/links.rs";

    let mut trespassers = Vec::new();
    let mut door_found = false;

    for (name, source) in sources() {
        let sql = code(&source);
        let name = name.replace('\\', "/");

        if name == DOOR {
            door_found = true;
            assert!(
                sql.contains("RELATE"),
                "{DOOR} no longer contains a RELATE — either the door moved and \
                 this test is now guarding nothing, or edges are being written \
                 somewhere else"
            );
            continue;
        }

        // `tagged` is a different relation with a different gate: its endpoint
        // is a topic, which is curated vocabulary rather than a typed object,
        // so `Catalog::edge` has nothing to say about it. `RELATE $o->tagged->`
        // in the objects repository is therefore legitimate, and only
        // `->link->` is fenced here.
        if sql.contains("->link->") {
            trespassers.push(name);
        }
    }

    assert!(
        door_found,
        "{DOOR} was not found — this test is checking nothing"
    );
    assert!(
        trespassers.is_empty(),
        "these files create `link` edges directly, bypassing `Catalog::edge`:\n\n  {}\n\n\
         The database cannot express \"an object whose kind is `person`\", so \
         the endpoint rule lives in Rust and has exactly one enforcement point. \
         An edge written around it is one no traversal can trust.",
        trespassers.join("\n  ")
    );
}

#[test]
fn the_import_path_goes_through_the_catalog_like_everything_else() {
    // The likeliest place for the gate to be quietly reopened, because an
    // import already has the object in hand and calling the constructor looks
    // like ceremony. It is not: a hand-edited file is exactly the input the
    // validation exists for.
    let portable =
        std::fs::read_to_string(store_src().join("portable.rs")).expect("portable.rs is readable");
    let sql = code(&portable);

    assert!(
        sql.contains("catalog") && sql.contains(".object("),
        "the importer must build objects through `Catalog::object`; if it \
         stopped doing so, an exported file becomes a way to write anything at \
         all into the object table"
    );
    assert!(sql.contains(".edge("), "and edges through `Catalog::edge`");
}
