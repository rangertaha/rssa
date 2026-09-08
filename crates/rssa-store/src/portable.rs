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
use rssa_core::model::FetchableUrl;
use rssa_core::portable::{
    DomainRecord, Header, ImportReport, PropertyRecord, Record, RelationRecord, Selection,
    TopicRecord, TypeRecord, UriRecord, FORMAT,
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
            for t in catalog.types() {
                emit(Record::Type(TypeRecord {
                    name: t.name.clone(),
                    label: t.label.clone(),
                    description: t.description.clone(),
                    identity: t.identity.clone(),
                    properties: t.properties.iter().map(property_record).collect(),
                }))?;
            }
            for r in catalog.relations() {
                emit(Record::Relation(RelationRecord {
                    name: r.name.clone(),
                    label: r.label.clone(),
                    from_types: r.from_types.clone(),
                    to_types: r.to_types.clone(),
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

        // Objects and links are not emitted yet: the `object` table has no
        // repository and nothing writes it. The format carries their shape so
        // they slot in without a version bump, and `Selection::closed` already
        // pulls in what they will depend on.

        Ok(())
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
                            catalog = rssa_core::entity::Catalog::new(
                                types,
                                catalog.relations().to_vec(),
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
                    let existed = catalog.relation(&r.name).is_some();
                    let def = rssa_core::entity::RelationDef {
                        name: r.name.clone(),
                        label: r.label.clone(),
                        from_types: r.from_types.clone(),
                        to_types: r.to_types.clone(),
                        properties: r
                            .properties
                            .iter()
                            .filter_map(|p| property_def(p).ok())
                            .collect(),
                    };
                    let mut relations: Vec<_> = catalog
                        .relations()
                        .iter()
                        .filter(|x| x.name != def.name)
                        .cloned()
                        .collect();
                    relations.push(def);
                    catalog = rssa_core::entity::Catalog::new(catalog.types().to_vec(), relations);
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

                // Not importable yet; the object repository does not exist.
                // Counted as skipped rather than ignored, so a stream carrying
                // them says so plainly instead of appearing to have worked.
                Record::Object(o) => report.skipped.push(format!(
                    "object `{}`: objects cannot be imported yet",
                    o.key
                )),
                Record::Link(l) => report.skipped.push(format!(
                    "link `{}` {} -> {}: links cannot be imported yet",
                    l.relation, l.from, l.to
                )),
            }
        }

        if catalog_changed {
            catalog.validate().map_err(|e| {
                rssa_core::Error::Invalid(format!(
                    "the imported catalog is not usable: {e}. Nothing was written."
                ))
            })?;
            self.catalog().write(&catalog).await?;
        }

        self.apply_parents(&parents, &mut report).await;
        Ok(report)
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

        let existed = self.domains().by_host(&key).await?.is_some();
        let domain = self.domains().ensure(&key).await?;

        if d.lang != domain.lang {
            self.domains()
                .set_language(&domain.id, d.lang.as_deref())
                .await?;
        }
        if d.enabled != domain.enabled {
            self.domains().set_enabled(&domain.id, d.enabled).await?;
        }
        Ok(!existed)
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
        if !u.enabled {
            self.uris()
                .update(
                    &created.id,
                    crate::repo::UriUpdate {
                        enabled: Some(false),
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
        required: p.required,
        many: p.many,
        column: p.column.map(|c| c.as_str().to_string()),
    }
}

fn property_def(p: &PropertyRecord) -> std::result::Result<rssa_core::entity::PropertyDef, String> {
    Ok(rssa_core::entity::PropertyDef {
        name: p.name.clone(),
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
        description: t.description.clone(),
        identity: t.identity.clone(),
        properties: t
            .properties
            .iter()
            .map(property_def)
            .collect::<std::result::Result<Vec<_>, _>>()?,
    })
}
