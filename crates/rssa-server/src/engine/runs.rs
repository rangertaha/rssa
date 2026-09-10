//! Assembling a run.
//!
//! A URI may name several downloaders — `-d feed -d html` is the arrangement
//! this exists for — and each produces its own outcome. A run is not finished
//! until all of them have reported, and its status depends on all of them: one
//! downloader failing while another produced items is not the same as every
//! one failing, and only the second is the URI's fault.
//!
//! # This was a lane, and is not any more
//!
//! It ran as a `merge` task consuming a `DownloadResult` channel, keeping a map
//! of runs in flight and counting reports against an expected total. All of
//! that was bookkeeping for a hop that did not need to exist: `run_job` in the
//! download lane spawns every downloader of ONE job and drains them itself, so
//! it has always known when a run is complete. The map, the counting and the
//! channel only rediscovered it.
//!
//! # And it no longer merges
//!
//! The name was accurate once. Two downloaders see the same story through
//! different windows — the feed gives clean metadata and a truncated summary,
//! the page gives the full body — so this grouped items by identity and folded
//! each group.
//!
//! `Objects::upsert` does that now, by `key`, at the store. It has to: a
//! contribution arriving next week cannot be folded in memory, and having both
//! meant one article merged differently depending on whether its two sources
//! arrived in the same run. Contributions now flow through and meet at the
//! store, on the single code path every later contribution takes.
//!
//! # What it does do: key and deduplicate ITEMS
//!
//! Between a downloader's raw item and the object the pipeline receives there
//! is an item — normalized values under the type's property names — and that
//! is where identity is settled. Each item is keyed
//! ([`rssa_plugins::item::key`]) and the store is asked, once per run, which
//! of those keys this URI has already stored. Those are dropped here, before
//! anything becomes an object, so the pipeline's stages and the exporters only
//! ever see what is new. This used to be two stages on objects, and every
//! stage before `dedupe` was paid for on items about to be thrown away.

use chrono::Utc;
use rssa_core::bus::{Event, EventBus, SchedulerCmd};
use rssa_core::entity::{Catalog, PropertyValue};
use rssa_core::model::Object;
use rssa_core::model::{DomainId, ExtractRule, RawItem, RunStatus, UriId};
use rssa_core::plugin::{Batch, BatchStats};
use rssa_plugins::item::{Identity, Item};
use std::collections::{BTreeMap, HashSet};
use tokio::sync::mpsc;
use uuid::Uuid;

/// One run being assembled: every downloader a URI names, reporting into it.
///
/// # Why this is not a lane
///
/// It used to be. A `merge` task consumed a `DownloadResult` channel, kept a
/// `HashMap` of runs in flight, counted how many downloaders had reported
/// against how many were expected, and emitted a batch when the count matched.
///
/// All of that existed because the results took a detour through a channel and
/// had to be demultiplexed on the other side. They do not: `run_job` in the
/// download lane spawns every downloader of ONE job and drains them itself, so
/// it already knows when a run is complete. The map, the counting and the
/// channel were bookkeeping for a hop that did not need to exist.
///
/// What is left is assembly, and it is genuinely necessary: a URI naming
/// `-d feed -d html` produces two outcomes, and the run's status depends on
/// both. Merging is no longer part of it — two contributions to one article
/// now meet at the store, where `Objects::upsert` folds them by key.
pub struct Assembly {
    uri: UriId,
    domain: DomainId,
    /// How many downloaders this run named. Still needed after the counting
    /// went, because it is what tells a run where EVERY downloader failed from
    /// one where only some did — and only the first is the URI's failure.
    expected: usize,
    /// `(downloader name, items)` for each downloader that produced items.
    contributions: Vec<(String, Vec<RawItem>)>,
    errors: Vec<String>,
    /// Whether every failure so far was our own shutdown rather than a fault
    /// of the source. Such a run is `Skipped`, which the bookkeeper does not
    /// charge against the source.
    all_cancelled: bool,
    /// Whether every failure so far was transient. A run is only treated as
    /// permanently broken when nothing that failed might succeed next time.
    all_transient: bool,
    /// Whether every failure so far was ours rather than the publisher's — a
    /// downloader that panicked, not a publisher that refused us. Only a
    /// publisher's fault reaches the URI's health and its backoff.
    all_ours: bool,
    /// Set when at least one downloader answered 304.
    any_not_modified: bool,
    started: std::time::Instant,
    /// What goes into an item's key.
    identity: Identity,
}

impl Assembly {
    pub fn new(uri: UriId, domain: DomainId, expected: usize, identity: Identity) -> Self {
        Self {
            uri,
            domain,
            expected,
            identity,
            contributions: Vec::new(),
            errors: Vec::new(),
            all_cancelled: true,
            all_transient: true,
            all_ours: true,
            any_not_modified: false,
            started: std::time::Instant::now(),
        }
    }

    /// Take one downloader's outcome.
    ///
    /// Side effects that belong to a single downloader's report happen here —
    /// adopting the feed's title, storing its validators, writing down a hub,
    /// registering what it discovered — because they are about THAT fetch and
    /// not about the run.
    #[allow(clippy::too_many_arguments)]
    pub async fn absorb(
        &mut self,
        downloader: String,
        outcome: Result<rssa_core::plugin::Fetched, rssa_core::bus::DownloadError>,
        store: &rssa_store::Store,
        commands: &mpsc::Sender<SchedulerCmd>,
        events: &EventBus,
        discovery_enabled: bool,
        websub_enabled: bool,
    ) {
        match outcome {
            Ok(fetched) => {
                if fetched.not_modified {
                    self.any_not_modified = true;
                }
                // Adopt the feed's own title when the source has none.
                //
                // Every downloader has always reported this and nothing ever
                // read it, so a URI's title was only ever what a human
                // typed — which is almost never, since `feed create` takes a
                // URL. Two filters match on it (`GET /feeds?q=` and the TUI's
                // F4), so `rssa feed list -q "Hacker News"` matched nothing.
                //
                // Only when it is unset: a title the user chose is theirs, and
                // a publisher renaming their feed should not overwrite it.
                if let Some(title) = fetched
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    if let Err(e) = adopt_title(store, &self.uri, title).await {
                        tracing::debug!(source = %self.uri, "could not store the title: {e}");
                    }
                }

                // Store the HTTP validators so the next fetch of this URI can
                // be conditional. This task is the only one that sees them.
                if fetched.cache.etag.is_some() || fetched.cache.last_modified.is_some() {
                    if let Err(e) = store
                        .uris()
                        .set_cache_hints(
                            &self.uri,
                            fetched.cache.etag.clone(),
                            fetched.cache.last_modified.clone(),
                        )
                        .await
                    {
                        tracing::debug!(source = %self.uri, "could not store validators: {e}");
                    }
                }
                // A hub the feed declares is written down and nothing more.
                // Subscribing means a POST to a third party, and this lane sits
                // between a schedule firing and an article being stored — the
                // one place in the system that must not wait on somebody else's
                // server. The websub task picks the row up on its own cadence.
                if let Some(push) = &fetched.push {
                    if websub_enabled {
                        record_hub(store, &self.uri, push).await;
                    }
                }

                // URIs the downloader found beneath this one become child
                // sources, which is what grows the DOMAIN -> URI -> URI chain
                // and makes `rssa feed scan` do anything.
                if !fetched.discovered.is_empty() && discovery_enabled {
                    register_discovered(store, commands, events, &self.uri, &fetched.discovered)
                        .await;
                }

                if !fetched.items.is_empty() {
                    self.contributions.push((downloader, fetched.items));
                }
            }
            Err(e) => {
                // A run counts as permanently broken only when nothing that
                // failed might succeed next time.
                self.all_cancelled &= e.cancelled;
                self.all_transient &= e.transient;
                self.all_ours &= e.fault == rssa_core::bus::Fault::Ours;
                self.errors.push(format!("{downloader}: {}", e.message));
            }
        }
    }

    /// Every downloader has reported: decide the run and emit its batch.
    pub async fn finish(
        self,
        run_id: Uuid,
        store: &rssa_store::Store,
        events: &EventBus,
        merged: &mpsc::Sender<Batch>,
    ) {
        let Assembly {
            uri: source,
            domain,
            contributions,
            errors,
            all_cancelled,
            all_transient,
            all_ours,
            any_not_modified,
            started,
            expected,
            identity,
        } = self;

        // Did EVERY downloader fail, or only some of them?
        //
        // The difference decides whether the run is the URI's failure, and
        // the empty-items path below used to ask only `!errors.is_empty()`.
        // Consider the arrangement this lane exists for: `-d feed -d html`,
        // where the publisher has removed `/feed.xml` but the page still works.
        // On any poll where the page answers 304 — the steady state between
        // publications — there are no items AND one error, so the run was
        // recorded `Failed`, the source was charged a permanent failure, and
        // the backoff put it out of reach for an hour. The downloader that was
        // WORKING then stopped being polled, and its items were genuinely
        // missed. The non-empty path forty lines down already gets this right:
        // it carries the failure as `partial_error` and calls the run `Ok`.
        let every_downloader_failed = errors.len() >= expected;

        let found: u64 = contributions
            .iter()
            .map(|(_, items)| items.len() as u64)
            .sum();
        // Read per batch from the store, like everything else derived, so a
        // type written at runtime takes effect without a restart.
        let catalog = store.types();
        let now = Utc::now();
        // The URI's own extraction rules, once per run. They run HERE, on the
        // document the downloader handed over, before the item is keyed: a
        // rule that reads the canonical URL out of the page is what the key
        // should be made from, and a rule that resolves a relative path needs
        // the link as published, not as canonicalized.
        let rules = match store.uris().get(&source).await {
            Ok(Some(uri)) => uri.extract_rules,
            Ok(None) => Vec::new(),
            Err(e) => {
                tracing::warn!(source = %source, "could not read the uri's rules: {e}");
                Vec::new()
            }
        };
        let mut extracted = extract_all(contributions, &rules, &catalog, now);
        for each in &mut extracted {
            each.key = rssa_plugins::item::key(&each.item, &source, &identity);
        }

        // What was collected, as collected — BEFORE duplicates are dropped,
        // because a story seen again is a story collected again, and the
        // event's `collected` is what says so. One row per key; the store
        // refreshes an existing one. Never fails the run: what arrived is
        // still made into objects.
        let collected: Vec<rssa_core::model::NewEvent> = extracted
            .iter()
            .map(|each| {
                let d =
                    rssa_core::derive::derive_fields(&catalog, &each.item.kind, &each.item.fields);
                rssa_core::model::NewEvent {
                    key: each.key.clone(),
                    url: d.url,
                    title: d.name,
                    summary: d.summary,
                    published: d.published_at,
                }
            })
            .collect();
        if let Err(e) = store.events().record(&source, &collected, now).await {
            tracing::warn!(source = %source, "could not record what was collected: {e}");
        }

        let duplicates = drop_stored(store, &source, &mut extracted).await;
        let mut items: Vec<Object> = extracted
            .into_iter()
            .map(|each| to_object(each, now, &catalog))
            .collect();

        // The site's own language, when it has one, before the pipeline runs.
        //
        // `whatlang` detects 69 languages and there are rather more than 69.
        // Icelandic is not among them, so an Icelandic article is not
        // *sometimes* misdetected — it is GUARANTEED to be labelled as one of
        // the 69, with a confidence score that measures only which wrong answer
        // fits best. A real crawl of `visir.is` filed 48 articles as Welsh and
        // 19 as Tagalog, every one of them Icelandic, and nothing anywhere
        // reported a problem. For a *global* news service that is systematic
        // rather than unlucky.
        //
        // So the order of authority is: what the feed itself declared, then
        // what the site is known to publish in, then detection. Each is more
        // specific evidence than the next, and detection is the fallback for a
        // site nobody has told us about — which is what it is genuinely good
        // at. The `language` stage skips an object that already has a `lang`,
        // so setting it here is all this takes.
        //
        // Read per batch rather than cached: a lane holding its own copy of
        // derived state is a shape this codebase has retired once already, and
        // one point read against a domain the ingest path just wrote is
        // nothing beside the fetch it followed.
        if !items.is_empty() {
            apply_site_language(store, &domain, &mut items).await;
        }

        // Nothing to process: report the run and move on without troubling the
        // pipeline. An unchanged feed takes this path on almost every poll.
        if items.is_empty() {
            let status = if !errors.is_empty() && all_cancelled {
                // We stopped it, so it is not the URI's failure.
                RunStatus::Skipped
            } else if every_downloader_failed && !errors.is_empty() {
                RunStatus::Failed
            } else if any_not_modified {
                RunStatus::Unchanged
            } else {
                RunStatus::Ok
            };
            events.publish(Event::RunFinished {
                run_id,
                uri: source,
                status,
                stats: BatchStats {
                    found,
                    duplicates,
                    ..Default::default()
                },
                elapsed_ms: started.elapsed().as_millis() as u64,
                // Reported either way: a partial failure that does not fail the
                // run still has to reach the URI's record, or `record_success`
                // clears `last_error` and a publisher who has removed one of two
                // endpoints looks perfectly healthy for ever.
                error: (!errors.is_empty()).then(|| {
                    if every_downloader_failed {
                        errors.join("; ")
                    } else {
                        format!("some downloaders failed: {}", errors.join("; "))
                    }
                }),
                // A downloader failing is usually the publisher's business: a
                // 404, a refused connection, a document that is not a feed.
                // Not when every failure was ours — a downloader that panicked
                // — which the bookkeeper must not charge to the source.
                fault: if all_ours {
                    rssa_core::bus::Fault::Ours
                } else {
                    rssa_core::bus::Fault::Publisher
                },
                transient: all_transient,
                at: Utc::now(),
            });
            return;
        }

        let mut batch = Batch::new(run_id, source, domain, items);
        batch.stats.found = found;
        batch.stats.duplicates = duplicates;
        // A downloader failed but another produced items, so the run is not a
        // failure — and it is not clean either. Carried on the batch so the
        // exporter's `RunFinished` can say so; dropping it here reported a
        // publisher who had removed their RSS endpoint as perfectly healthy,
        // for ever, because `record_success` clears `last_error`. A cancelled
        // fetch is left out: we stopped it, so it is not the URI's fault.
        batch.partial_error = (!errors.is_empty() && !all_cancelled)
            .then(|| format!("some downloaders failed: {}", errors.join("; ")));

        // A closed channel means the pipeline is gone and we are shutting
        // down. Nothing to report about it that the shutdown has not already
        // said.
        let _ = merged.send(batch).await;
    }
}

/// How much of a publisher's own title for their feed we will adopt.
///
/// Generous for a feed title and far short of anything that would disturb a
/// list view. The value is not the point; having a bound is.
const MAX_ADOPTED_TITLE: usize = 200;

/// Give a source the title its feed reports, if it does not already have one.
///
/// The title is a publisher's string, so it gets the same treatment every other
/// publisher string gets — tags out, entities decoded, whitespace collapsed —
/// and a length cap on top. It went into the database verbatim before: a title
/// containing markup, newlines or a megabyte of padding was stored as-is and
/// then rendered in every feed list, and because a source adopts a title only
/// once, one bad first fetch named it permanently.
///
/// A title that cleans away to nothing is not adopted at all, which leaves the
/// source showing its URL — the same thing it showed before the fetch, and
/// better than an empty name.
async fn adopt_title(
    store: &rssa_store::Store,
    source: &UriId,
    title: &str,
) -> rssa_core::Result<()> {
    let cleaned = rssa_plugins::stages::normalize::clean_text(title);
    let cleaned = match cleaned.char_indices().nth(MAX_ADOPTED_TITLE) {
        Some((cut, _)) => cleaned[..cut].trim_end().to_string(),
        None => cleaned,
    };
    if cleaned.is_empty() {
        return Ok(());
    }

    let Some(existing) = store.uris().get(source).await? else {
        return Ok(());
    };
    if existing.title.is_some() {
        return Ok(());
    }

    store
        .uris()
        .update(
            source,
            rssa_store::repo::UriUpdate {
                clear_title: false,
                title: Some(cleaned),
                ..Default::default()
            },
        )
        .await?;
    Ok(())
}

/// Cap on how many URIs one fetch may add. Discovery on a large site can
/// surface thousands of links; adding them all would turn one scan into a crawl
/// nobody asked for.
const MAX_DISCOVERED_PER_RUN: usize = 50;

/// Turn discovered URIs into child sources of the one they were found on.
///
/// Each inherits the parent's domain and its schedules, so a discovered feed is
/// polled as often as the page it was found on. Already-tracked URLs are
/// skipped rather than reported as errors — rediscovering the same feed on
/// every scan is the normal case.
/// Whether discovery may track what it finds.
///
/// Discovery pins every source it creates to one downloader, so an operator who
/// switched that one off has switched discovery off. It hard-codes the name and
/// so walked past the check the API applies, creating sources that could never
/// be fetched — and, before the fault was corrected, marked them failing for it
/// before anyone had asked them for anything.
/// Note a discovered hub against its URI.
///
/// Failures are logged and dropped. A hub that could not be written down means
/// this feed keeps being polled, which is exactly what it was doing before — the
/// wrong thing to fail a fetch over.
async fn record_hub(
    store: &rssa_store::Store,
    uri: &rssa_core::model::UriId,
    push: &rssa_core::model::PushEndpoints,
) {
    // The callback id travels in a URL that anonymous third parties hold, so it
    // is 128 bits of randomness rather than anything derived from the feed. The
    // secret is separate and never leaves the database.
    let id = rssa_core::model::SubscriptionId::new(
        uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string(),
    );
    let secret =
        uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string();

    match store
        .subscriptions()
        .discovered(&id, uri, &push.hub, &push.topic, &secret)
        .await
    {
        Ok(true) => tracing::info!(
            source = %uri,
            hub = %push.hub,
            topic = %push.topic,
            "a hub was discovered; a subscribe will be sent"
        ),
        Ok(false) => {}
        Err(e) => tracing::debug!(source = %uri, "could not record the hub: {e}"),
    }
}

pub fn discovery_downloader_enabled(config: &rssa_core::config::Config) -> bool {
    config.downloader_enabled(crate::DISCOVERED_DOWNLOADER)
}

async fn register_discovered(
    store: &rssa_store::Store,
    commands: &mpsc::Sender<SchedulerCmd>,
    events: &EventBus,
    parent_id: &UriId,
    discovered: &[url::Url],
) {
    let Ok(Some(parent)) = store.uris().get(parent_id).await else {
        return;
    };
    for url in discovered.iter().take(MAX_DISCOVERED_PER_RUN) {
        match store.uris().by_url(url).await {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(e) => {
                tracing::debug!(%url, "could not check for an existing source: {e}");
                continue;
            }
        }

        // A URL from a publisher's own markup, so the check belongs here as
        // much as anywhere: `<link rel="alternate" href="ftp://…">` used to
        // create a feed the scheduler could never fetch, which then failed on
        // every run for ever. `FetchableUrl` is the one producer for that
        // judgement now, and `Uris::create` takes nothing else.
        let fetchable = match rssa_core::model::FetchableUrl::of(url) {
            Ok(url) => url,
            Err(e) => {
                tracing::debug!(%url, "ignoring a discovered URI: {e}");
                continue;
            }
        };

        let created = store
            .uris()
            // The domain is derived from the feed's OWN url now, inside
            // `create`. Passing the parent's filed a feed advertised on another
            // host — `feeds.<brand>.com`, a CDN split — under the parent's
            // site, where it inherited the wrong `enabled` flag and was
            // enabled, disabled and deleted with a site it is not on.
            .create(
                &fetchable,
                vec![crate::DISCOVERED_DOWNLOADER.to_string()],
                parent.schedules.clone(),
                Some(parent_id),
                Default::default(),
            )
            .await;

        match created {
            Ok(source) => {
                tracing::info!(%url, parent = %parent_id, "discovered a new URI");
                events.publish(Event::UriDiscovered {
                    uri: source.id.clone(),
                    parent: Some(parent_id.clone()),
                    url: url.to_string(),
                    at: Utc::now(),
                });
                let _ = commands.send(SchedulerCmd::Upsert(source.id)).await;
            }
            // A concurrent run of the same scan got there first.
            Err(rssa_core::Error::Invalid(_)) => {}
            Err(e) => tracing::warn!(%url, "could not register a discovered URI: {e}"),
        }
    }
}

/// Stamp the site's declared language on anything that does not have one.
///
/// Failures are logged and dropped. A domain that could not be read means the
/// `language` stage detects as it did before, which is the previous behaviour
/// rather than a new one — the wrong thing to fail a whole batch over.
async fn apply_site_language(store: &rssa_store::Store, domain: &DomainId, objects: &mut [Object]) {
    let lang = match store.domains().get(domain).await {
        Ok(Some(domain)) => domain.lang,
        Ok(None) => None,
        Err(e) => {
            tracing::debug!(%domain, "could not read the site's language: {e}");
            None
        }
    };
    let Some(lang) = lang.map(|l| l.trim().to_string()).filter(|l| !l.is_empty()) else {
        return;
    };

    for object in objects {
        // A feed that declared its own language keeps it. That is the most
        // specific evidence there is: the publisher said so, about this feed.
        if object.text("lang").is_some() {
            continue;
        }
        object.set_text("lang", lang.clone());
    }
}

/// One downloader's item, keyed and waiting to become an object.
pub struct Extracted {
    pub item: Item,
    /// Set by the assembly once every item is in hand; empty until then.
    pub key: String,
    /// Which downloader produced it.
    pub downloader: String,
    /// Which rule wrote each field, as `kind:selector`, for the fields a rule
    /// wrote.
    pub property_source: BTreeMap<String, String>,
    /// `media` and anything a plugin added. Not declared properties, so not
    /// on the item — `extra` is the untyped scratch space for values the
    /// catalog does not describe.
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Every downloader's raw items, as items, in the order they arrived.
///
/// The order is not incidental: it decides which contribution `upsert` sees
/// first, and therefore which one is the incumbent the merge policy compares
/// against.
pub fn extract_all(
    contributions: Vec<(String, Vec<RawItem>)>,
    rules: &[ExtractRule],
    catalog: &Catalog,
    now: chrono::DateTime<Utc>,
) -> Vec<Extracted> {
    contributions
        .into_iter()
        .flat_map(|(downloader, raws)| {
            raws.into_iter().map(move |raw| {
                let mut extra = raw.extra.clone();
                if !raw.media.is_empty() {
                    if let Ok(media) = serde_json::to_value(&raw.media) {
                        extra.insert("media".to_string(), media);
                    }
                }
                let (item, property_source) = to_item(raw, rules, catalog, now);
                Extracted {
                    item,
                    key: String::new(),
                    downloader: downloader.clone(),
                    property_source,
                    extra,
                }
            })
        })
        .collect()
}

/// Drop what this URI has already stored, and say how many that was.
///
/// One query for the whole run. A key that is stored means one of two very
/// different things, and the URI is what tells them apart:
///
/// - **The same source saying the same thing again.** A feed polled hourly
///   lists the same twenty stories; those are duplicates, and dropping them
///   is what keeps the steady state cheap.
/// - **A second source contributing.** An article page fetched because a
///   feed linked to it keys the same — both key on the URL — and it is not a
///   duplicate. It is the other half of the object: the feed knows the date
///   and the guid, the page knows the body. It goes through, and
///   `Objects::upsert` folds it in.
///
/// A store that cannot answer is logged and treated as holding nothing. The
/// unique index still refuses a duplicate at the store, and the exporter
/// counts that as a duplicate rather than a failure — so the cost of a wrong
/// answer here is work, never a lost or doubled object.
async fn drop_stored(
    store: &rssa_store::Store,
    uri: &UriId,
    extracted: &mut Vec<Extracted>,
) -> u64 {
    if extracted.is_empty() {
        return 0;
    }
    let keys: Vec<String> = extracted.iter().map(|e| e.key.clone()).collect();
    let stored: HashSet<(String, UriId)> = match store.objects().stored_by(&keys).await {
        Ok(rows) => rows.into_iter().collect(),
        Err(e) => {
            tracing::warn!(source = %uri, "could not check for stored items: {e}");
            return 0;
        }
    };
    if stored.is_empty() {
        return 0;
    }
    let before = extracted.len();
    extracted.retain(|e| !stored.contains(&(e.key.clone(), uri.clone())));
    (before - extracted.len()) as u64
}

/// The item's own picture, if the feed named one.
///
/// The first `image` in the item's media: a `media:thumbnail`, an
/// `itunes:image`, or an image enclosure. Feeds routinely carry more than one
/// — a podcast has its artwork and its audio, a photo gallery has several —
/// and the first is the one the publisher listed first, which is as good an
/// answer as this can give and better than none.
///
/// This is the feed half of what `og:image` is for a page. Both exist because
/// a publisher chooses one representative image per item, and until now rssa
/// only ever read the page's.
pub fn lead_image(media: &[rssa_core::model::Media]) -> Option<String> {
    media
        .iter()
        .find(|m| m.kind == rssa_core::model::MediaKind::Image)
        .map(|m| m.url.clone())
        .filter(|u| !u.trim().is_empty())
}

/// When the feed says the item was last changed, as distinct from published.
///
/// Only when the two differ. `RawItem.published` falls back to `updated` when a
/// feed gives no publication date, so without this check an item with one date
/// would report having been modified at the moment it appeared — which reads as
/// a story that was rewritten and was not.
pub fn modified_at(
    published: Option<chrono::DateTime<Utc>>,
    updated: Option<chrono::DateTime<Utc>>,
) -> Option<String> {
    let updated = updated?;
    (Some(updated) != published).then(|| updated.to_rfc3339())
}

/// `to_object` with the crawl's context stubbed out, for tests.
///
/// The mapping from a feed item to an article is what these assert, and a URI
/// id and a clock are two things a test would have to invent to reach it —
/// inventions that then read as part of what is being tested.
pub fn object_for_test(raw: RawItem) -> Object {
    let now = chrono::Utc::now();
    let catalog = rssa_core::entity::default_catalog();
    let mut extracted = extract_all(vec![("test".to_string(), vec![raw])], &[], &catalog, now)
        .pop()
        .expect("one item in, one out");
    extracted.key =
        rssa_plugins::item::key(&extracted.item, &UriId::new("u"), &Identity::default());
    to_object(extracted, now, &catalog)
}

/// A downloader's fixed vocabulary, as an item — after the URI's rules.
///
/// # Why this is an item and not an object
///
/// A `RawItem` is what every downloader produces — a feed entry, a scraped
/// page, a JSON record all arrive shaped the same way, because a parser has to
/// target something fixed. Its fields are named for what they MEAN, and an
/// item's keys are the property names of a type, so the mapping is one place
/// and one place only: here.
///
/// Everything after it goes through [`rssa_plugins::item::transform`], the same
/// door the extraction-rule path uses. That is what makes relationship keys and
/// unknown keys work for downloaders too, rather than only for rules.
///
/// # The rules run here, on the document, before anything is keyed
///
/// Extraction is what produces an item — Scrapy's shape, and the reason is
/// identity. A URI's rules read the feed's own markup (`<content:encoded>`,
/// else the summary): a canonical-URL rule is what the key should be computed
/// from, and a relative path in an `img@src` must resolve against the link as
/// published, before canonicalization drops its trailing slash. As a pipeline
/// stage, the rules ran after the key was fixed and after the URL had been
/// rewritten, and both of those were silently wrong. The `fields` stage
/// remains for one thing only: a page `extract` fetched.
///
/// # Values are normalized on the way in
///
/// A feed's `<content:encoded>` is raw HTML and its `<pubDate>` is RFC 2822.
/// A value a rule wrote was normalized as the rule matched, with the rule and
/// the document in hand; every other value is normalized here against its
/// target property's declared kind. Either way an item is clean before
/// anything else sees it.
fn to_item(
    raw: RawItem,
    rules: &[ExtractRule],
    catalog: &Catalog,
    now: chrono::DateTime<Utc>,
) -> (Item, BTreeMap<String, String>) {
    let image = lead_image(&raw.media);
    let modified = modified_at(raw.published, raw.updated);
    let published = raw.published.or(raw.updated).map(|d| d.to_rfc3339());

    // Resolving relative URLs needs the page they came from, and a downloader's
    // item carries its own address. Anything relative in a feed is relative to
    // the entry's link — AS PUBLISHED, which is why this is read before the
    // `url` normalizer has canonicalized it.
    let base = raw.url.as_deref().and_then(|u| url::Url::parse(u).ok());
    let ctx = rssa_plugins::normalizers::Context { base, now };

    let kind = rssa_core::entity::ARTICLE;

    // The document the rules read: the feed's HTML, or its summary.
    let document = raw
        .content
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .or(raw.summary.as_deref())
        .unwrap_or_default()
        .to_string();

    // What the feed said, on a scratch object the rules act on. Seeded so
    // the shipped defaults fill gaps and never overwrite a feed's title with
    // an `<h1>` from inside the body — the layering `fields::apply_rules`
    // implements and this reuses.
    //
    // Seeded NORMALIZED, by each property's kind, except `url`. A feed title
    // that is markup and nothing else cleans away to nothing, and a default
    // that fills only what is unset must see it unset — seeded raw it was
    // present, the default stepped aside, and the item then lost its title
    // to normalization and was dropped. `url` stays as published because it
    // is the base a relative match resolves against, and canonicalization
    // drops the trailing slash a relative path needs.
    let mut scratch = Object::empty(kind);
    let kind_of = |name: &str| {
        catalog
            .get_type(kind)
            .and_then(|t| t.properties.iter().find(|p| p.name == name))
            .map(|p| p.kind)
    };
    let raw_fields: Vec<(&str, Option<String>)> = vec![
        ("title", raw.title),
        ("url", raw.url),
        ("summary", raw.summary),
        ("content", raw.content),
        ("author", raw.author),
        ("guid", raw.guid),
        ("image", image),
        ("modified_at", modified),
        ("published_at", published),
    ];
    for (name, value) in &raw_fields {
        let Some(value) = value.as_deref().filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        if *name == "url" {
            scratch.set_text(name, value);
            continue;
        }
        match kind_of(name) {
            Some(k) => {
                if let Some(v) = rssa_plugins::normalizers::normalize(k, value, &ctx) {
                    scratch.properties.insert(name.to_string(), v);
                }
            }
            None => scratch.set_text(name, value),
        }
    }
    if !raw.categories.is_empty() {
        scratch.properties.insert(
            "categories".to_string(),
            PropertyValue::List(
                raw.categories
                    .iter()
                    .map(|c| PropertyValue::Text(c.clone()))
                    .collect(),
            ),
        );
    }
    if !document.trim().is_empty() {
        rssa_plugins::stages::fields::apply_rules_in(catalog, rules, &document, &mut scratch);
    }
    let mut property_source = std::mem::take(&mut scratch.property_source);

    let mut item = Item::new(kind);
    for (name, value) in scratch.properties {
        // ONE normalization per value. The seeded values were normalized by
        // kind above; a value a rule wrote was normalized as the rule matched,
        // by the same catalog. Normalizing twice is not harmless: `text`
        // strips tags and then decodes entities, so escaped markup a first
        // pass correctly left as text — `&lt;div&gt;` in a headline about
        // HTML — is a tag to the second pass, and gone. Only `url` is
        // normalized here, because it was seeded raw to serve as the base.
        let normalized = match value {
            PropertyValue::List(items) => serde_json::Value::Array(
                items
                    .into_iter()
                    .filter_map(|v| match v {
                        PropertyValue::Text(s) => Some(serde_json::Value::String(s)),
                        _ => None,
                    })
                    .collect(),
            ),
            PropertyValue::Text(s) if name == "url" => {
                match kind_of("url").and_then(|k| rssa_plugins::normalizers::normalize(k, &s, &ctx))
                {
                    Some(PropertyValue::Text(t)) => serde_json::Value::String(t),
                    _ => serde_json::Value::Null,
                }
            }
            PropertyValue::Text(s) => serde_json::Value::String(s),
            PropertyValue::Int(i) => serde_json::Value::from(i),
            PropertyValue::Float(f) => serde_json::Value::from(f),
            PropertyValue::Bool(b) => serde_json::Value::Bool(b),
        };
        if normalized.is_null() {
            // Dropped, so no rule wrote what is there.
            property_source.remove(&name);
        } else {
            item.fields.insert(name, normalized);
        }
    }

    (item, property_source)
}

/// Turn one keyed item into an object.
///
/// # Not built through the catalog here
///
/// This produces an `Object` directly rather than a `TypedObject`, because the
/// pipeline still has to run: `normalize` rewrites the text, `fields` may
/// replace properties outright. Validating now would check a half-made thing.
/// The catalog gate is at the STORE, which is the last point where anything
/// can be written and therefore the only one where the check has to hold.
fn to_object(extracted: Extracted, now: chrono::DateTime<Utc>, catalog: &Catalog) -> Object {
    let Extracted {
        item,
        key,
        downloader,
        property_source,
        extra,
    } = extracted;
    let built = rssa_plugins::item::transform(&item, catalog);

    if !built.unknown.is_empty() {
        // A downloader producing a key the type has no place for. Not fatal —
        // the rest of the item is fine — but it is a mapping that has fallen
        // out of step with the catalog, and silence is how that persists.
        tracing::debug!(
            keys = ?built.unknown,
            "downloader item carried keys `{}` does not declare",
            item.kind
        );
    }

    let mut object = built.object;
    object.key = key;
    object.property_source = property_source;
    object.provenance.push(downloader);
    object.extra = extra;
    object.fetched_at = now;
    object
}

#[cfg(test)]
mod contributions_are_not_folded_here {
    //! Two downloaders' items both leave this lane.
    //!
    //! # Why the fold went
    //!
    //! This lane used to group a run's items by identity and combine them in
    //! memory before the pipeline saw them. `Objects::upsert` combines them
    //! again at the store, by `key`, when a later contribution arrives — so
    //! the same question was answered by two functions, and both files
    //! described them as one policy.
    //!
    //! They had already drifted: the lane was plain "longest wins" while the
    //! store refused to replace a body that did not look truncated. Two
    //! contributions for one article therefore produced a different object
    //! depending on whether they arrived together or a week apart.
    //!
    //! The store's is the one that has to exist — a contribution arriving next
    //! week cannot be folded in memory — so this one is the one that goes.
    //! Both items now flow through and meet at the store, which is the single
    //! implementation, exercised by every path rather than by one of them.

    use super::{extract_all, to_object};
    use rssa_core::model::{Object, RawItem, UriId};
    use rssa_plugins::item::Identity;

    fn item(url: &str, content: Option<&str>) -> RawItem {
        RawItem {
            url: Some(url.to_string()),
            title: Some("Fed holds rates steady".into()),
            content: content.map(str::to_string),
            ..Default::default()
        }
    }

    /// The assembly's path from raw items to objects, minus the store.
    fn merge(contributions: Vec<(String, Vec<RawItem>)>) -> Vec<Object> {
        let now = chrono::Utc::now();
        let catalog = rssa_core::entity::default_catalog();
        let uri = UriId::new("u");
        extract_all(contributions, &[], &catalog, now)
            .into_iter()
            .map(|mut e| {
                e.key = rssa_plugins::item::key(&e.item, &uri, &Identity::default());
                to_object(e, now, &catalog)
            })
            .collect()
    }

    #[test]
    fn one_article_seen_by_two_downloaders_yields_two_objects() {
        let out = merge(vec![
            (
                "feed".to_string(),
                vec![item("https://example.com/a", Some("A teaser"))],
            ),
            (
                "html".to_string(),
                vec![item("https://example.com/a", Some("The whole body."))],
            ),
        ]);

        assert_eq!(
            out.len(),
            2,
            "both contributions reach the store, which is where they combine"
        );
        // The same key, and `upsert` folds the second into the first — the
        // same code path a contribution arriving a week later takes.
        assert_eq!(out[0].key, out[1].key);
        assert_eq!(out[0].provenance, vec!["feed".to_string()]);
        assert_eq!(out[1].provenance, vec!["html".to_string()]);
    }

    #[test]
    fn the_order_items_arrived_in_is_the_order_they_leave_in() {
        // Not incidental: it decides which contribution `upsert` sees first,
        // and therefore which one is the incumbent the merge policy compares
        // against.
        let out = merge(vec![
            (
                "feed".to_string(),
                vec![
                    item("https://example.com/a", None),
                    item("https://example.com/b", None),
                ],
            ),
            (
                "html".to_string(),
                vec![item("https://example.com/c", None)],
            ),
        ]);

        let urls: Vec<&str> = out.iter().filter_map(|o| o.text("url")).collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/a",
                "https://example.com/b",
                "https://example.com/c"
            ]
        );
    }
}
