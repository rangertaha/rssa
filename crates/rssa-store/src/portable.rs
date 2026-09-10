//! The store's half of the portable format: writing a stream, and applying one.
//!
//! See `rssa_core::portable` for the format. This module streams domains,
//! URIs and events out in dependency order, and upserts each record on the
//! way in by its natural key.

use crate::Store;
use rssa_core::model::{DomainId, Event, FetchableUrl, UriId};
use rssa_core::portable::{
    DomainRecord, EventRecord, Header, ImportReport, Record, Selection, UriRecord, FORMAT,
};
use rssa_core::Result;
use std::collections::HashMap;

impl Store {
    /// Write the selected records to `emit`, in dependency order.
    ///
    /// Streams: events are read in pages by id, never all at once, so an
    /// installation with a million of them exports in constant memory.
    pub async fn export<F>(&self, selection: Selection, mut emit: F) -> Result<()>
    where
        F: FnMut(Record) -> Result<()>,
    {
        let selection = selection.closed();
        let mut contains = Vec::new();
        if selection.crawl {
            contains.extend(["domain", "uri"].map(String::from));
        }
        if selection.events {
            contains.push("event".into());
        }
        emit(Record::Header(Header {
            contains,
            ..Header::default()
        }))?;

        let domains = self.domains().list().await?;
        let uris = self.uris().list().await?;
        let host_of: HashMap<DomainId, String> = domains
            .iter()
            .map(|d| (d.id.clone(), d.host.clone()))
            .collect();
        let url_of: HashMap<UriId, String> = uris
            .iter()
            .map(|u| (u.id.clone(), u.url.to_string()))
            .collect();

        if selection.crawl {
            for domain in &domains {
                emit(Record::Domain(DomainRecord {
                    host: domain.host.clone(),
                    title: domain.title.clone(),
                    lang: domain.lang.clone(),
                    tags: domain.tags.clone(),
                    enabled: domain.enabled,
                }))?;
            }
            for uri in &uris {
                let Some(host) = host_of.get(&uri.domain) else {
                    // A URI whose domain row is gone: an importer could not
                    // place it, and inventing a domain would create a site
                    // nobody tracked.
                    continue;
                };
                emit(Record::Uri(UriRecord {
                    url: uri.url.to_string(),
                    domain: host.clone(),
                    title: uri.title.clone(),
                    parent: uri.parent.as_ref().and_then(|p| url_of.get(p).cloned()),
                    downloaders: uri.downloaders.clone(),
                    schedules: uri.schedules.clone(),
                    config: uri.config.clone(),
                    rules: uri.extract_rules.clone(),
                    enabled: uri.enabled,
                }))?;
            }
        }

        if selection.events {
            const PAGE: usize = 500;
            let mut after: Option<String> = None;
            loop {
                let page = self.events().scan_after(after.as_deref(), PAGE).await?;
                if page.is_empty() {
                    break;
                }
                for event in &page {
                    let Some(uri) = url_of.get(&event.uri) else {
                        continue;
                    };
                    emit(Record::Event(EventRecord {
                        uri: uri.clone(),
                        url: event.url.clone(),
                        title: event.title.clone(),
                        summary: event.summary.clone(),
                        published: event.published,
                        collected: Some(event.collected),
                        modified: event.modified,
                        extra: event.extra.clone(),
                        provenance: event.provenance.clone(),
                        valid: event.valid,
                    }))?;
                }
                after = page.last().map(|e| e.url.clone());
                if page.len() < PAGE {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Apply a stream. Every record is an upsert by natural key; a record
    /// that cannot be applied is reported in `skipped` and the rest go on.
    pub async fn import(&self, records: impl IntoIterator<Item = Record>) -> Result<ImportReport> {
        let mut report = ImportReport::default();
        let mut parents: Vec<(String, String)> = Vec::new();
        let mut seen_header = false;

        for record in records {
            match record {
                Record::Header(header) => {
                    seen_header = true;
                    if header.rssa != FORMAT {
                        return Err(rssa_core::Error::Invalid(format!(
                            "this stream is format {} and this rssa reads format {FORMAT}",
                            header.rssa
                        )));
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
                Record::Event(e) => match self.import_event(&e).await {
                    Ok(crate::repo::Stored::Created) => report.events_created += 1,
                    Ok(_) => report.events_updated += 1,
                    Err(err) => report.skipped.push(format!("event `{}`: {err}", e.url)),
                },
            }
        }

        if !seen_header {
            return Err(rssa_core::Error::Invalid(
                "the stream has no header line".into(),
            ));
        }
        self.apply_parents(&parents, &mut report).await;
        Ok(report)
    }

    async fn import_event(&self, e: &EventRecord) -> Result<crate::repo::Stored> {
        let url = url::Url::parse(&e.uri)
            .map_err(|err| rssa_core::Error::Invalid(format!("`{}` is not a URL: {err}", e.uri)))?;
        // The URI must be tracked here: an event is a fact about a crawl of
        // it, and inventing one would create a feed nobody asked for.
        let Some(uri) = self.uris().by_url(&url).await? else {
            return Err(rssa_core::Error::Invalid(format!(
                "its uri `{}` is not tracked here",
                e.uri
            )));
        };
        let now = chrono::Utc::now();
        let mut event = Event::new(
            uri.id.clone(),
            uri.domain.clone(),
            e.collected.unwrap_or(now),
        );
        event.url = e.url.clone();
        event.title = e.title.clone();
        event.summary = e.summary.clone();
        event.published = e.published;
        event.modified = e.modified;
        event.extra = e.extra.clone();
        event.provenance = e.provenance.clone();
        event.valid = e.valid;
        self.events().store(&event).await
    }

    /// Returns whether the domain was created.
    async fn import_domain(&self, d: &DomainRecord) -> Result<bool> {
        // `DomainKey::of` takes a URL, and this record carries a bare host, so
        // it is parsed as one rather than the key being built by hand — two
        // ways of deriving that key is how one origin became two rows.
        let url = url::Url::parse(&format!("https://{}/", d.host))
            .map_err(|e| rssa_core::Error::Invalid(format!("`{}` is not a host: {e}", d.host)))?;
        let key = crate::repo::DomainKey::of(&url)?;

        // The common case first, in ONE statement: a seed is thousands of
        // domains that do not exist yet.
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
        // poll: a `ftp://` in an imported list is refused here rather than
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
        // `Uris::create` takes no title and no enabled flag, so both are
        // applied here in one update.
        if u.title.is_some() || !u.enabled {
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

    /// Link children to parents, once every URI exists. A missing parent is
    /// not an error: a discovery chain is a convenience.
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
            if child.parent.as_ref() == Some(&parent.id) {
                continue;
            }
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
