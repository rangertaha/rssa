//! Reading and writing the portable export.
//!
//! The format and the reasoning behind it live in [`rssa_core::portable`]. This
//! is the half that talks to the database.
//!
//! # Export streams; import is transactional per record
//!
//! Export hands each record to a callback as it is produced rather than
//! building a `Vec`, because objects are unbounded and a crawl of two thousand
//! sites produces millions of them. Nothing here ever holds the whole export.
//!
//! Import applies one record at a time and **reports** what it could not use
//! rather than failing the run. One malformed URL in a list of two thousand
//! should not discard the other 1,999 — a caller that wants strictness checks
//! that `skipped` is empty.

use crate::Store;
use rssa_core::entity::PropertyValue;
use rssa_core::model::FetchableUrl;
use rssa_core::model::ObjectId;
use rssa_core::portable::{
    DomainRecord, Header, ImportReport, LinkRecord, ObjectRecord, PropertyRecord, Record,
    RelationRecord, Selection, TopicRecord, TypeRecord, UriRecord, FORMAT,
};
use rssa_core::Result;

impl Store {
    /// Produce the export, handing each record to `emit` in dependency order.
    ///
    /// `emit` may fail — it is usually writing to a socket or a file — and the
    /// first failure stops the export rather than being swallowed. An export
    /// that silently truncated would be worse than one that errored, because
    /// the file would still look like a complete crawl definition.
    pub async fn export<F>(&self, selection: Selection, mut emit: F) -> Result<()>
    where
        F: FnMut(Record) -> Result<()>,
    {
        let selection = selection.closed();

        let mut contains = Vec::new();
        if selection.catalog {
            contains.push("type".into());
            contains.push("relation".into());
        }
        if selection.crawl {
            contains.push("topic".into());
            contains.push("domain".into());
            contains.push("uri".into());
        }
        if selection.objects {
            contains.push("object".into());
        }
        if selection.links {
            contains.push("link".into());
        }

        emit(Record::Header(Header {
            contains,
            ..Default::default()
        }))?;

        if selection.catalog {
            let catalog = self.catalog().load().await?;
            // Before the types: a type's property may say it uses one, and the
            // importer resolves that as it reads.
            for shared in catalog.shared() {
                emit(Record::SharedProperty(
                    rssa_core::portable::SharedPropertyRecord {
                        name: shared.name.clone(),
                        kind: shared.kind,
                        column: shared.column.map(|c| c.as_str().to_string()),
                        description: shared.description.clone(),
                    },
                ))?;
            }
            for t in catalog.types() {
                emit(Record::Type(TypeRecord {
                    name: t.name.clone(),
                    label: t.label.clone(),
                    plural: t.plural.clone(),
                    description: t.description.clone(),
                    identity: t.identity.clone(),
                    properties: t.properties.iter().map(property_record).collect(),
                }))?;
            }
            for r in catalog.relations() {
                emit(Record::Relation(RelationRecord {
                    name: r.name.clone(),
                    order: r.order,
                    label: r.label.clone(),
                    plural: r.plural.clone(),
                    description: r.description.clone(),
                    from: r.from.clone(),
                    object: r.object.clone(),
                    required: r.required,
                    from_property: r.from_property.clone(),
                    cardinality: Some(r.cardinality.as_str().to_string()),
                    properties: r.properties.iter().map(property_record).collect(),
                }))?;
            }
        }

        if selection.crawl {
            for topic in self.topics().list().await? {
                emit(Record::Topic(TopicRecord {
                    name: topic.name,
                    description: topic.description,
                }))?;
            }

            // Domains before URIs, and a URI names its domain by host, so the
            // stream is readable top to bottom with no back-references.
            let domains = self.domains().list().await?;
            for domain in &domains {
                emit(Record::Domain(DomainRecord {
                    host: domain.host.clone(),
                    title: domain.title.clone(),
                    lang: domain.lang.clone(),
                    tags: domain.tags.clone(),
                    enabled: domain.enabled,
                }))?;
            }

            let uris = self.uris().list().await?;
            // Parents are named by URL, so a child can be emitted before its
            // parent without breaking the import — but emitting parents first
            // keeps the file readable, and discovery trees are shallow.
            let by_id: std::collections::HashMap<_, _> =
                uris.iter().map(|u| (u.id.clone(), u.url.clone())).collect();
            let host_of: std::collections::HashMap<_, _> = domains
                .iter()
                .map(|d| (d.id.clone(), d.host.clone()))
                .collect();

            for uri in &uris {
                let Some(host) = host_of.get(&uri.domain) else {
                    // A URI whose domain row is gone. Skipping it is right: an
                    // importer could not place it, and inventing a domain from
                    // the URL would quietly create a site nobody tracked.
                    continue;
                };
                emit(Record::Uri(UriRecord {
                    url: uri.url.to_string(),
                    domain: host.clone(),
                    title: uri.title.clone(),
                    parent: uri
                        .parent
                        .as_ref()
                        .and_then(|p| by_id.get(p))
                        .map(|u| u.to_string()),
                    downloaders: uri.downloaders.clone(),
                    schedules: uri.schedules.clone(),
                    config: uri.config.clone(),
                    rules: uri.extract_rules.clone(),
                    enabled: uri.enabled,
                }))?;
            }
        }

        if selection.objects {
            // Keyset paging, not a `list()`. A crawl of two thousand sites
            // holds millions of objects with their article bodies attached, and
            // the whole reason `export` takes a callback is that the caller
            // writes each record to a socket rather than accumulating them. A
            // `SELECT *` here would undo that in one line.
            //
            // It is also the only paging that survives the engine inserting
            // while the export runs: an offset scan silently skips or repeats
            // rows and reports having exported everything either way.
            let uri_url: std::collections::HashMap<_, _> = self
                .uris()
                .list()
                .await?
                .into_iter()
                .map(|u| (u.id, u.url.to_string()))
                .collect();
            let topic_name: std::collections::HashMap<_, _> = self
                .topics()
                .list()
                .await?
                .into_iter()
                .map(|t| (t.id, t.name))
                .collect();

            const PAGE: usize = 500;
            let mut cursor = None;
            loop {
                let page = self.objects().scan_after(cursor.as_ref(), PAGE).await?;
                if page.is_empty() {
                    break;
                }
                cursor = page.last().and_then(|o| o.id.clone());
                let short = page.len() < PAGE;

                for object in page {
                    emit(Record::Object(ObjectRecord {
                        key: object.key,
                        type_name: object.kind,
                        uris: object
                            .sources
                            .iter()
                            .filter_map(|u| uri_url.get(u).cloned())
                            .collect(),
                        properties: object
                            .properties
                            .into_iter()
                            .map(|(name, value)| {
                                let json =
                                    serde_json::to_value(&value).unwrap_or(serde_json::Value::Null);
                                (name, json)
                            })
                            .collect(),
                        property_source: object.property_source,
                        // Names, not ids: a topic in the destination is the
                        // same topic if it is called the same thing, and an id
                        // from another installation means nothing here.
                        topics: object
                            .topics
                            .iter()
                            .filter_map(|t| topic_name.get(t).cloned())
                            .collect(),
                        fetched_at: Some(object.fetched_at),
                    }))?;
                }

                if short {
                    break;
                }
            }
        }

        if selection.links {
            // Endpoints are emitted as object KEYS, so the whole graph is
            // addressable by natural identity and an edge means the same thing
            // in the destination as it did here. Record ids would not survive
            // the trip.
            let keys = self.object_keys().await?;

            const PAGE: usize = 500;
            let mut cursor: Option<String> = None;
            loop {
                let page = self.links().scan_after(cursor.as_deref(), PAGE).await?;
                if page.is_empty() {
                    break;
                }
                let short = page.len() < PAGE;
                cursor = match page.last() {
                    Some(last) => self.links().cursor(last).await?,
                    None => break,
                };

                for link in page {
                    // An edge whose endpoint has been pruned is dropped rather
                    // than emitted with a dangling key: an importer could not
                    // place it, and inventing the object would be worse.
                    let (Some(from), Some(to)) = (keys.get(&link.from), keys.get(&link.to)) else {
                        continue;
                    };
                    emit(Record::Link(LinkRecord {
                        relation: link.kind,
                        from: from.clone(),
                        to: to.clone(),
                        properties: link
                            .properties
                            .into_iter()
                            .map(|(name, value)| {
                                (
                                    name,
                                    serde_json::to_value(&value).unwrap_or(serde_json::Value::Null),
                                )
                            })
                            .collect(),
                    }))?;
                }

                if short || cursor.is_none() {
                    break;
                }
            }
        }

        Ok(())
    }

    /// Every object's id and key.
    ///
    /// Held in memory on purpose, unlike the objects themselves: an id and a
    /// hex key are a hundred bytes where an article is kilobytes, and the
    /// alternative is a lookup per edge.
    async fn object_keys(&self) -> Result<std::collections::HashMap<ObjectId, String>> {
        let mut out = std::collections::HashMap::new();
        let mut cursor = None;
        loop {
            let page = self.objects().scan_after(cursor.as_ref(), 1000).await?;
            if page.is_empty() {
                break;
            }
            cursor = page.last().and_then(|o| o.id.clone());
            let short = page.len() < 1000;
            for object in page {
                if let Some(id) = object.id {
                    out.insert(id, object.key);
                }
            }
            if short {
                break;
            }
        }
        Ok(out)
    }

    /// Apply an export, upserting by natural key.
    ///
    /// Idempotent: importing the same stream twice changes nothing the second
    /// time, because every record is addressed by host, url or name rather than
    /// by the record id it had wherever it came from.
    pub async fn import(&self, records: impl IntoIterator<Item = Record>) -> Result<ImportReport> {
        let mut report = ImportReport::default();
        // Applied after every URI exists, since a parent may be named before it
        // is defined.
        let mut parents: Vec<(String, String)> = Vec::new();
        // Applied after every object exists, since an edge may name one before
        // it is defined.
        let mut links: Vec<LinkRecord> = Vec::new();
        // How many objects each URI gained, so its counter can be raised once.
        let mut counted: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        let mut catalog_changed = false;
        let mut catalog = self.catalog().load().await?;

        for record in records {
            match record {
                Record::Header(header) => {
                    if header.rssa != FORMAT {
                        return Err(rssa_core::Error::Invalid(format!(
                            "this export is format {}, and this rssa reads format {FORMAT}. \
                             Refusing rather than guessing: a stream that half-imports leaves \
                             a partial crawl definition that looks complete.",
                            header.rssa
                        )));
                    }
                }

                Record::SharedProperty(sp) => {
                    let def = rssa_core::entity::SharedPropertyDef {
                        name: sp.name.clone(),
                        kind: sp.kind,
                        column: sp
                            .column
                            .as_deref()
                            .and_then(rssa_core::entity::Column::parse),
                        description: sp.description.clone(),
                    };
                    let mut shared: Vec<_> = catalog
                        .shared()
                        .iter()
                        .filter(|x| x.name != def.name)
                        .cloned()
                        .collect();
                    shared.push(def);
                    catalog = rssa_core::entity::Catalog::with_shared(
                        catalog.types().to_vec(),
                        catalog.relations().to_vec(),
                        shared,
                    );
                    catalog_changed = true;
                }

                Record::Type(t) => {
                    let existed = catalog.get_type(&t.name).is_some();
                    match type_def(&t) {
                        Ok(def) => {
                            let mut types: Vec<_> = catalog
                                .types()
                                .iter()
                                .filter(|x| x.name != def.name)
                                .cloned()
                                .collect();
                            types.push(def);
                            // `with_shared`, not `new`: rebuilding without the
                            // shared declarations drops them, and a later type
                            // that uses one then fails to validate — which is
                            // how a stream that exported correctly refused to
                            // import itself.
                            catalog = rssa_core::entity::Catalog::with_shared(
                                types,
                                catalog.relations().to_vec(),
                                catalog.shared().to_vec(),
                            );
                            catalog_changed = true;
                            if existed {
                                report.types_updated += 1;
                            } else {
                                report.types_created += 1;
                            }
                        }
                        Err(e) => report.skipped.push(format!("type `{}`: {e}", t.name)),
                    }
                }

                Record::Relation(r) => {
                    // Counted before the catalog is rebuilt, or every relation
                    // reads as new: the write is an upsert, so a re-import
                    // changes nothing but was reporting five creations.
                    let existed = catalog.relation_of(&r.from, &r.name).is_some();
                    let def = rssa_core::entity::RelationDef {
                        name: r.name.clone(),
                        order: r.order,
                        label: r.label.clone(),
                        plural: r.plural.clone(),
                        description: r.description.clone(),
                        from: r.from.clone(),
                        object: r.object.clone(),
                        required: r.required,
                        from_property: r.from_property.clone(),
                        cardinality: r
                            .cardinality
                            .as_deref()
                            .and_then(rssa_core::entity::Cardinality::parse)
                            .unwrap_or_default(),
                        properties: r
                            .properties
                            .iter()
                            .filter_map(|p| property_def(p).ok())
                            .collect(),
                    };
                    let mut relations: Vec<_> = catalog
                        .relations()
                        .iter()
                        // By owner AND name: a relationship's name is unique
                        // only within its owner, so `person.same_as` must not
                        // displace `organization.same_as`.
                        .filter(|x| !(x.from == def.from && x.name == def.name))
                        .cloned()
                        .collect();
                    relations.push(def);
                    catalog = rssa_core::entity::Catalog::with_shared(
                        catalog.types().to_vec(),
                        relations,
                        catalog.shared().to_vec(),
                    );
                    catalog_changed = true;
                    if existed {
                        report.relations_updated += 1;
                    } else {
                        report.relations_created += 1;
                    }
                }

                Record::Topic(t) => {
                    if self.topics().by_name(&t.name).await?.is_none() {
                        match self
                            .topics()
                            .create(&t.name, t.description.as_deref())
                            .await
                        {
                            Ok(_) => report.topics_created += 1,
                            Err(e) => report.skipped.push(format!("topic `{}`: {e}", t.name)),
                        }
                    }
                }

                Record::Domain(d) => match self.import_domain(&d).await {
                    Ok(true) => report.domains_created += 1,
                    Ok(false) => report.domains_updated += 1,
                    Err(e) => report.skipped.push(format!("domain `{}`: {e}", d.host)),
                },

                Record::Uri(u) => {
                    if let Some(parent) = &u.parent {
                        parents.push((u.url.clone(), parent.clone()));
                    }
                    match self.import_uri(&u).await {
                        Ok(true) => report.uris_created += 1,
                        Ok(false) => report.uris_updated += 1,
                        Err(e) => report.skipped.push(format!("uri `{}`: {e}", u.url)),
                    }
                }

                Record::Object(o) => {
                    // The catalog may have been widened by type records
                    // earlier in this very stream, and it is only written
                    // after the loop — so validate against the in-memory
                    // snapshot rather than `self.types()`, which is still the
                    // catalog this installation started with. Otherwise an
                    // export that carries both a new type and its objects
                    // refuses every one of them.
                    match self.import_object(&catalog, &o).await {
                        Ok(imported) => {
                            if imported.created {
                                report.objects_created += 1;
                            } else {
                                report.objects_updated += 1;
                            }
                            // Counted per URI and applied in one write at the
                            // end, not once per object: a two-thousand-site
                            // import would otherwise contend on the same few
                            // URI rows for every article it carried. Every
                            // URI that newly found the object, whether the
                            // object itself is new — that is what the counter
                            // means.
                            for url in imported.newly_found {
                                *counted.entry(url).or_insert(0) += 1;
                            }
                        }
                        Err(e) => report.skipped.push(format!("object `{}`: {e}", o.key)),
                    }
                }

                // Held back until every object exists. An edge names its
                // endpoints by key, and a stream may legitimately name one
                // before it is defined — the dependency ORDER puts objects
                // first, but a hand-written file need not.
                Record::Link(l) => links.push(l),
            }
        }

        if catalog_changed {
            catalog.validate().map_err(|e| {
                rssa_core::Error::Invalid(format!(
                    "the imported catalog is not usable: {e}. Nothing was written."
                ))
            })?;
            self.catalog().write(&catalog).await?;
            // The snapshot every later write validates against — the links
            // below, and every crawl until the next restart. Without this a
            // relationship the stream declared was written to the database
            // and refused by `apply_links` ten lines later, and objects of a
            // type the stream declared were refused at the store until the
            // daemon was restarted.
            self.reload_catalog().await?;
        }

        self.apply_parents(&parents, &mut report).await;
        self.apply_links(&links, &mut report).await;
        self.apply_counts(&counted, &mut report).await;
        Ok(report)
    }

    /// Write one object, keyed by its natural identity.
    ///
    /// Returns whether it was created. An object that is already present is
    /// **left alone**, not rewritten: `key` is a content fingerprint, so a
    /// second copy of it is the same story, and overwriting would replace what
    /// this installation extracted — possibly with better rules — with whatever
    /// the file happened to carry.
    async fn import_object(
        &self,
        catalog: &rssa_core::entity::Catalog,
        record: &ObjectRecord,
    ) -> Result<Imported> {
        // Which URIs found it, of the ones this installation tracks. An
        // object is not specific to a website, so one whose sites are not all
        // here is imported with the sites that are — and one whose sites are
        // none of them is refused rather than attached to an arbitrary URI:
        // the per-URI object count is maintained against the `found` edge,
        // and a wrong answer here corrupts it.
        let mut found_by = Vec::new();
        for url in &record.uris {
            let parsed = url::Url::parse(url)
                .map_err(|e| rssa_core::Error::Invalid(format!("`{url}` is not a url: {e}")))?;
            if let Some(uri) = self.uris().by_url(&parsed).await? {
                found_by.push((url.clone(), uri.id));
            }
        }
        if found_by.is_empty() {
            return Err(rssa_core::Error::Invalid(if record.uris.is_empty() {
                "no uri: an object must say which URI found it".into()
            } else {
                format!(
                    "the uris that found it are not tracked here: {}",
                    record.uris.join(", ")
                )
            }));
        }

        // Already here: it gains the sources the file says found it, and
        // nothing else. Before this the object was skipped whole, so a file
        // saying a second feed carried it left the object held by the first
        // alone — and deleted with it.
        if let Some(id) = self.objects().id_by_key(&record.key).await? {
            let mut newly_found = Vec::new();
            for (url, uri) in &found_by {
                if self.objects().sight(uri, &id).await? {
                    newly_found.push(url.clone());
                }
            }
            return Ok(Imported {
                created: false,
                newly_found,
            });
        }

        let mut properties = std::collections::BTreeMap::new();
        for (name, value) in &record.properties {
            let parsed: PropertyValue = serde_json::from_value(value.clone()).map_err(|e| {
                rssa_core::Error::Invalid(format!("property `{name}` is not a usable value: {e}"))
            })?;
            properties.insert(name.clone(), parsed);
        }

        let typed = catalog
            .object(&record.type_name, properties)
            .map_err(|e| rssa_core::Error::Invalid(e.to_string()))?;

        let Some(id) = self
            .objects()
            .insert(
                &typed,
                &crate::repo::Stored {
                    uri: &found_by[0].1,
                    key: &record.key,
                    provenance: &["import".to_string()],
                    property_source: &record.property_source,
                    // An export carries the declared surface, not a plugin's
                    // scratch: `extra`'s shape belongs to whatever produced it
                    // and means nothing in another installation.
                    extra: &Default::default(),
                },
            )
            .await?
        else {
            // Another writer got there between the check and the insert. The
            // unique index settled it, which is the whole reason the check is
            // not the guarantee.
            return Ok(Imported {
                created: false,
                newly_found: Vec::new(),
            });
        };
        for (_, uri) in &found_by[1..] {
            self.objects().sight(uri, &id).await?;
        }

        // Topics by name. One that does not exist here is created rather than
        // dropped: the alternative is an import that succeeds and quietly loses
        // the tags, which is exactly the failure the round-trip tests exist for.
        for name in &record.topics {
            let topic = match self.topics().by_name(name).await? {
                Some(t) => t.id,
                None => self.topics().create(name, None).await?.id,
            };
            // 1.0: an export carries no degree yet, and a tag that arrives
            // without one was asserted outright rather than scored. When
            // `Object::topics` carries the degree, this carries it too.
            self.objects().add_topic(&id, &topic, false, 1.0).await?;
        }

        Ok(Imported {
            created: true,
            newly_found: found_by.into_iter().map(|(url, _)| url).collect(),
        })
    }

    /// Raise each URI's object counter by what the import gave it.
    ///
    /// `object_count` is a cache of a count, and a cache that is only
    /// maintained on one of the two write paths is a number that drifts. It is
    /// what `rssa feed list` prints and what the per-domain totals sum, so an
    /// imported feed showing 0 while holding two thousand objects is the meter
    /// being confidently wrong — worse than not having one.
    async fn apply_counts(
        &self,
        counted: &std::collections::HashMap<String, u64>,
        report: &mut ImportReport,
    ) {
        for (url, n) in counted {
            let found = match url::Url::parse(url) {
                Ok(parsed) => self.uris().by_url(&parsed).await,
                Err(e) => Err(rssa_core::Error::Invalid(e.to_string())),
            };
            match found {
                Ok(Some(uri)) => {
                    if let Err(e) = self.uris().add_objects(&uri.id, *n).await {
                        report
                            .skipped
                            .push(format!("object count for `{url}`: {e}"));
                    }
                }
                // The objects imported; only the counter could not be raised.
                // Said out loud rather than swallowed, because the number it
                // leaves behind is wrong and nothing recomputes it.
                Ok(None) => report
                    .skipped
                    .push(format!("object count for `{url}`: the uri is gone")),
                Err(e) => report
                    .skipped
                    .push(format!("object count for `{url}`: {e}")),
            }
        }
    }

    /// Create the edges, once every object exists.
    ///
    /// Failures are reported per edge rather than aborting: a graph that names
    /// one object nobody tracks should still import the rest of itself.
    async fn apply_links(&self, links: &[LinkRecord], report: &mut ImportReport) {
        if links.is_empty() {
            return;
        }
        let catalog = self.types();

        for link in links {
            let (from, to) = match self.endpoints(link).await {
                Ok(pair) => pair,
                Err(e) => {
                    report.skipped.push(format!(
                        "link `{}` {} -> {}: {e}",
                        link.relation, link.from, link.to
                    ));
                    continue;
                }
            };

            let mut properties = std::collections::BTreeMap::new();
            for (name, value) in &link.properties {
                match serde_json::from_value::<PropertyValue>(value.clone()) {
                    Ok(v) => {
                        properties.insert(name.clone(), v);
                    }
                    Err(e) => {
                        report
                            .skipped
                            .push(format!("link `{}` property `{name}`: {e}", link.relation));
                    }
                }
            }

            // Through `Catalog::edge`, like everything else that writes an
            // edge. An import is not a privileged writer: a file asserting
            // `authored_by` from a place to a topic is refused here exactly as
            // an agent's request would be.
            let edge = match catalog.edge(&link.relation, &from.1, &to.1, properties) {
                Ok(edge) => edge,
                Err(e) => {
                    report
                        .skipped
                        .push(format!("link `{}`: {e}", link.relation));
                    continue;
                }
            };

            match self.links().relate(&edge, &from.0, &to.0).await {
                Ok(true) => report.links_created += 1,
                // Already there. Not counted, and not an error: an edge is an
                // assertion, and asserting it twice is the expected outcome of
                // re-importing a file. `Ok(_)` here reported a re-import as
                // having created every edge again.
                Ok(false) => {}
                Err(e) => report.skipped.push(format!(
                    "link `{}` {} -> {}: {e}",
                    link.relation, link.from, link.to
                )),
            }
        }
    }

    /// Both ends of an edge, as an id and the kind the catalog will check.
    async fn endpoints(
        &self,
        link: &LinkRecord,
    ) -> Result<((ObjectId, String), (ObjectId, String))> {
        let mut ends = Vec::with_capacity(2);
        for key in [&link.from, &link.to] {
            let Some(id) = self.objects().id_by_key(key).await? else {
                return Err(rssa_core::Error::Invalid(format!(
                    "no object with key `{key}`"
                )));
            };
            let Some(object) = self.objects().get(&id).await? else {
                return Err(rssa_core::Error::Invalid(format!(
                    "no object with key `{key}`"
                )));
            };
            ends.push((id, object.kind));
        }
        let to = ends.pop().expect("two endpoints");
        let from = ends.pop().expect("two endpoints");
        Ok((from, to))
    }

    /// Returns whether the domain was created.
    async fn import_domain(&self, d: &DomainRecord) -> Result<bool> {
        // `DomainKey::of` takes a URL, and this record carries a bare host, so
        // it is parsed as one rather than the key being built by hand — the
        // same rule the rest of the store follows, and for the same reason: two
        // ways of deriving that key is how one origin became two rows.
        let url = url::Url::parse(&format!("https://{}/", d.host))
            .map_err(|e| rssa_core::Error::Invalid(format!("`{}` is not a host: {e}", d.host)))?;
        let key = crate::repo::DomainKey::of(&url)?;

        // The common case first, in ONE statement: a seed is thousands of
        // domains that do not exist yet, and doing it as a read plus three
        // writes made a fresh install spend minutes waiting for the disk.
        if self
            .domains()
            .create_full(
                &key,
                d.title.as_deref(),
                d.lang.as_deref(),
                &d.tags,
                d.enabled,
            )
            .await?
            .is_some()
        {
            return Ok(true);
        }

        // It was already there. Now the reads are worth paying for, because
        // each setter is a write and most re-imports change nothing.
        let Some(domain) = self.domains().by_host(&key).await? else {
            return Err(rssa_core::Error::store(format!(
                "domain `{key}` vanished between two statements"
            )));
        };

        if d.lang.is_some() && d.lang != domain.lang {
            self.domains()
                .set_language(&domain.id, d.lang.as_deref())
                .await?;
        }
        if d.enabled != domain.enabled {
            self.domains().set_enabled(&domain.id, d.enabled).await?;
        }
        // Tags were exported and not imported: a seed's `country:gbr` survived
        // the write to the file and vanished on the way back in, silently, on
        // every one of 722 domains.
        if !d.tags.is_empty() && d.tags != domain.tags {
            self.domains().set_tags(&domain.id, &d.tags).await?;
        }
        Ok(false)
    }

    /// Returns whether the URI was created.
    async fn import_uri(&self, u: &UriRecord) -> Result<bool> {
        let url = url::Url::parse(&u.url)
            .map_err(|e| rssa_core::Error::Invalid(format!("`{}` is not a URL: {e}", u.url)))?;

        if let Some(existing) = self.uris().by_url(&url).await? {
            self.uris()
                .update(
                    &existing.id,
                    crate::repo::UriUpdate {
                        schedules: (!u.schedules.is_empty()).then(|| u.schedules.clone()),
                        downloaders: (!u.downloaders.is_empty()).then(|| u.downloaders.clone()),
                        enabled: Some(u.enabled),
                        title: u.title.clone(),
                        clear_title: false,
                        config: Some(u.config.clone()),
                        ..Default::default()
                    },
                )
                .await?;
            if !u.rules.is_empty() {
                self.uris()
                    .set_extract_rules(&existing.id, &u.rules)
                    .await?;
            }
            return Ok(false);
        }

        // `FetchableUrl` is the single judgement about what the scheduler can
        // poll. An imported list is exactly the place a `ftp://` or a
        // `javascript:` would arrive, and it is refused here rather than
        // becoming a URI that fails on every run for ever.
        let fetchable = FetchableUrl::of(&url)?;
        let created = self
            .uris()
            .create(
                &fetchable,
                u.downloaders.clone(),
                u.schedules.clone(),
                None,
                u.config.clone(),
            )
            .await?;

        if !u.rules.is_empty() {
            self.uris().set_extract_rules(&created.id, &u.rules).await?;
        }

        // `Uris::create` takes no title and no enabled flag — a new URI adopts
        // its domain's switch and learns its title from the feed it fetches —
        // so both are applied here, in one update rather than two.
        //
        // The title was being dropped entirely: `create` ignored it and the
        // code returned before any update, so a seed of 934 publications
        // imported 934 URIs and NOT ONE NAME. Nothing failed; the column is
        // nullable and a feed usually supplies a title on its first fetch, so
        // the loss only shows on a list of feeds that have never run.
        let needs_title = u.title.is_some();
        if needs_title || !u.enabled {
            self.uris()
                .update(
                    &created.id,
                    crate::repo::UriUpdate {
                        title: u.title.clone(),
                        enabled: (!u.enabled).then_some(false),
                        ..Default::default()
                    },
                )
                .await?;
        }
        Ok(true)
    }

    /// Link children to parents, once every URI exists.
    ///
    /// A missing parent is not an error. A discovery chain is a convenience —
    /// it shapes the TUI's tree — and losing it should not cost the URI.
    async fn apply_parents(&self, parents: &[(String, String)], report: &mut ImportReport) {
        for (child_url, parent_url) in parents {
            let (Ok(child), Ok(parent)) = (url::Url::parse(child_url), url::Url::parse(parent_url))
            else {
                continue;
            };
            let (Ok(Some(child)), Ok(Some(parent))) = (
                self.uris().by_url(&child).await,
                self.uris().by_url(&parent).await,
            ) else {
                continue;
            };
            if let Err(e) = self
                .uris()
                .update(
                    &child.id,
                    crate::repo::UriUpdate {
                        parent: Some(Some(parent.id)),
                        ..Default::default()
                    },
                )
                .await
            {
                report.skipped.push(format!("parent of `{child_url}`: {e}"));
            }
        }
    }
}

fn property_record(p: &rssa_core::entity::PropertyDef) -> PropertyRecord {
    PropertyRecord {
        name: p.name.clone(),
        kind: p.kind,
        order: p.order,
        label: p.label.clone(),
        plural: p.plural.clone(),
        description: p.description.clone(),
        regex: p.regex.clone(),
        required: p.required,
        many: p.many,
        column: p.column.map(|c| c.as_str().to_string()),
        shared: p.shared,
    }
}

fn property_def(p: &PropertyRecord) -> std::result::Result<rssa_core::entity::PropertyDef, String> {
    Ok(rssa_core::entity::PropertyDef {
        shared: p.shared,
        order: p.order,
        name: p.name.clone(),
        label: p.label.clone(),
        plural: p.plural.clone(),
        description: p.description.clone(),
        regex: p.regex.clone(),
        kind: p.kind,
        required: p.required,
        many: p.many,
        column: match &p.column {
            Some(c) => Some(
                rssa_core::entity::Column::parse(c)
                    .ok_or_else(|| format!("`{c}` is not a storage column"))?,
            ),
            None => None,
        },
    })
}

fn type_def(t: &TypeRecord) -> std::result::Result<rssa_core::entity::TypeDef, String> {
    Ok(rssa_core::entity::TypeDef {
        name: t.name.clone(),
        label: t.label.clone(),
        plural: t.plural.clone(),
        description: t.description.clone(),
        identity: t.identity.clone(),
        properties: t
            .properties
            .iter()
            .map(property_def)
            .collect::<std::result::Result<Vec<_>, _>>()?,
    })
}

/// What importing one object record did.
struct Imported {
    /// A new object, rather than one already here.
    created: bool,
    /// The URLs of the URIs that had not found the object before this import.
    newly_found: Vec<String>,
}
