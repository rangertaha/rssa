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
//! `Events::store` does that now, by URL, at the store. It has to: a
//! contribution arriving next week cannot be folded in memory, and having both
//! meant one article merged differently depending on whether its two sources
//! arrived in the same run. Contributions now flow through and meet at the
//! store, on the single code path every later contribution takes.
//!
//! # What it does do: build events and drop what is already stored
//!
//! A downloader's raw item becomes an event here (`to_event`), and the
//! event's URL is its identity. The store is asked, once per run, which of
//! those URLs it already holds. Those are dropped here, before anything
//! reaches a stage, so the pipeline and the exporters only ever see what is
//! new. This used to be two stages, and every stage before `dedupe` was paid
//! for on items about to be thrown away.

use chrono::Utc;
use rssa_core::bus::{Event, EventBus, SchedulerCmd};
use rssa_core::model::{DomainId, Event as Collected, ExtractRule, RawItem, RunStatus, UriId};
use rssa_core::plugin::{Batch, BatchStats};
use std::collections::HashSet;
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
/// now meet at the store, where `Events::store` folds them by URL.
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
}

impl Assembly {
    pub fn new(uri: UriId, domain: DomainId, expected: usize) -> Self {
        Self {
            uri,
            domain,
            expected,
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
        let now = Utc::now();
        // The URI's own extraction rules, once per run. They run HERE, on the
        // document the downloader handed over, before the event is keyed by
        // its URL: a rule that reads the canonical URL out of the page is
        // what the identity should be made from, and a rule that resolves a
        // relative path needs the link as published, not as canonicalized.
        let rules = match store.uris().get(&source).await {
            Ok(Some(uri)) => uri.extract_rules,
            Ok(None) => Vec::new(),
            Err(e) => {
                tracing::warn!(source = %source, "could not read the uri's rules: {e}");
                Vec::new()
            }
        };
        let mut items = events_of(contributions, &rules, &source, &domain, now);
        let duplicates = drop_stored(store, &source, &mut items, now).await;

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
        // at. The `language` stage skips an event that already has a `lang`,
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
async fn apply_site_language(
    store: &rssa_store::Store,
    domain: &DomainId,
    events: &mut [Collected],
) {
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
    for event in events {
        // A feed that declared its own language keeps it. That is the most
        // specific evidence there is: the publisher said so, about this feed.
        if event.lang().is_some() {
            continue;
        }
        event.set_text("lang", lang.clone());
    }
}

/// Every downloader's raw items, as events, in the order they arrived.
///
/// The order is not incidental: it decides which contribution the store
/// sees first, and therefore which one is the incumbent the merge policy
/// compares against.
pub fn events_of(
    contributions: Vec<(String, Vec<RawItem>)>,
    rules: &[ExtractRule],
    uri: &UriId,
    domain: &DomainId,
    now: chrono::DateTime<Utc>,
) -> Vec<Collected> {
    contributions
        .into_iter()
        .flat_map(|(downloader, raws)| {
            raws.into_iter().filter_map(move |raw| {
                let mut event = to_event(raw, rules, uri, domain, now)?;
                event.provenance.push(downloader.clone());
                Some(event)
            })
        })
        .collect()
}

/// Drop what this installation has already stored, and say how many that
/// was.
///
/// One query for the whole run. A story seen again is a story collected
/// again: the stored event's `collected` moves on, and nothing else is
/// spent on it — no stage, no exporter. A story the store has never seen
/// goes through.
///
/// A store that cannot answer is logged and treated as holding nothing. The
/// store folds a second arrival into the first, so the cost of a wrong
/// answer here is work, never a lost or doubled event.
async fn drop_stored(
    store: &rssa_store::Store,
    uri: &UriId,
    events: &mut Vec<Collected>,
    now: chrono::DateTime<Utc>,
) -> u64 {
    if events.is_empty() {
        return 0;
    }
    let urls: Vec<String> = events.iter().map(|e| e.url.clone()).collect();
    let stored: HashSet<String> = match store.events().stored_by(&urls).await {
        Ok(rows) => rows.into_iter().collect(),
        Err(e) => {
            tracing::warn!(source = %uri, "could not check for stored events: {e}");
            return 0;
        }
    };
    if stored.is_empty() {
        return 0;
    }
    let seen: Vec<String> = stored.iter().cloned().collect();
    if let Err(e) = store.events().touch(uri, &seen, now).await {
        tracing::warn!(source = %uri, "could not record a recollection: {e}");
    }
    let before = events.len();
    events.retain(|e| !stored.contains(&e.url));
    (before - events.len()) as u64
}

/// The item's own picture, if the feed named one.
///
/// The first `image` in the item's media: a `media:thumbnail`, an
/// `itunes:image`, or an image enclosure. Feeds routinely carry more than one
/// — a podcast has its artwork and its audio, a photo gallery has several —
/// and the first is the one the publisher listed first, which is as good an
/// answer as this can give and better than none.
pub fn lead_image(media: &[rssa_core::model::Media]) -> Option<String> {
    media
        .iter()
        .find(|m| m.kind == rssa_core::model::MediaKind::Image)
        .map(|m| m.url.clone())
        .filter(|u| !u.trim().is_empty())
}

/// When the site says the item was last changed, as distinct from published.
///
/// Only when the two differ. `RawItem.published` falls back to `updated` when a
/// feed gives no publication date, so without this check an item with one date
/// would report having been modified at the moment it appeared — which reads as
/// a story that was rewritten and was not.
pub fn modified_at(
    published: Option<chrono::DateTime<Utc>>,
    updated: Option<chrono::DateTime<Utc>>,
) -> Option<chrono::DateTime<Utc>> {
    let updated = updated?;
    (Some(updated) != published).then_some(updated)
}

/// `to_event` with the crawl's context stubbed out, for tests.
///
/// The mapping from a feed item to an event is what these assert, and a URI
/// id and a clock are two things a test would have to invent to reach it —
/// inventions that then read as part of what is being tested.
pub fn event_for_test(raw: RawItem) -> Option<Collected> {
    to_event(
        raw,
        &[],
        &UriId::new("u"),
        &DomainId::new("d"),
        chrono::Utc::now(),
    )
}

/// A downloader's fixed vocabulary, as an event — after the URI's rules.
///
/// # This is the spider's parse step
///
/// A `RawItem` is what every downloader produces — a feed entry, a scraped
/// page, a JSON record all arrive shaped the same way, because a parser has
/// to target something fixed. An event's fixed fields take what maps to
/// them; everything else the downloader knew goes to `extra` under its own
/// name, so nothing a downloader learned is lost and nothing has to be
/// declared anywhere.
///
/// # The rules run here, on the document, before the event is keyed
///
/// A URI's rules read the feed's own markup (`<content:encoded>`, else the
/// summary): a canonical-URL rule is what the identity should be made from,
/// and a relative path in an `img@src` must resolve against the link as
/// published, before canonicalization drops its trailing slash.
///
/// # Values are normalized on the way in
///
/// A feed's `<content:encoded>` is raw HTML and its `<pubDate>` is RFC 2822.
/// The text fields are cleaned, the URL is canonicalized LAST — it is the
/// base a rule's relative match resolves against — and an item that has no
/// usable URL after all that is not an event, because the URL is the
/// identity.
fn to_event(
    raw: RawItem,
    rules: &[ExtractRule],
    uri: &UriId,
    domain: &DomainId,
    now: chrono::DateTime<Utc>,
) -> Option<Collected> {
    use rssa_plugins::normalizers::{self, Context, Kind};

    // Resolving relative URLs needs the page they came from, and a
    // downloader's item carries its own address — AS PUBLISHED, which is why
    // this is read before the URL is canonicalized.
    let base = raw.url.as_deref().and_then(|u| url::Url::parse(u).ok());
    let ctx = Context { base, now };
    let text = |kind: Kind, value: Option<&str>| -> Option<String> {
        let value = value?.trim();
        if value.is_empty() {
            return None;
        }
        normalizers::normalize(kind, value, &ctx).and_then(|v| v.as_str().map(str::to_string))
    };

    let mut event = Collected::new(uri.clone(), domain.clone(), now);
    event.url = raw.url.clone().unwrap_or_default();
    event.title = text(Kind::Text, raw.title.as_deref()).unwrap_or_default();
    event.summary = text(Kind::Text, raw.summary.as_deref());
    event.published = raw.published.or(raw.updated);
    event.modified = modified_at(raw.published, raw.updated);
    if let Some(content) = text(Kind::Text, raw.content.as_deref()) {
        event.set_text("content", content);
    }
    if let Some(author) = text(Kind::String, raw.author.as_deref()) {
        event.set_text("author", author);
    }
    if let Some(guid) = text(Kind::String, raw.guid.as_deref()) {
        event.set_text("guid", guid);
    }
    if let Some(image) = lead_image(&raw.media).and_then(|i| text(Kind::Url, Some(&i))) {
        event.set_text("image", image);
    }
    if !raw.categories.is_empty() {
        event.extra.insert(
            "categories".into(),
            serde_json::Value::Array(
                raw.categories
                    .iter()
                    .map(|c| serde_json::Value::String(c.clone()))
                    .collect(),
            ),
        );
    }
    if !raw.media.is_empty() {
        if let Ok(media) = serde_json::to_value(&raw.media) {
            event.extra.insert("media".into(), media);
        }
    }
    for (name, value) in raw.extra {
        event.extra.entry(name).or_insert(value);
    }

    // The document the rules read: the feed's HTML, or its summary. The
    // rules act on the event itself — a site's rule may correct the title,
    // and the shipped defaults fill what is still missing.
    let document = raw
        .content
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .or(raw.summary.as_deref())
        .unwrap_or_default();
    if !document.trim().is_empty() {
        rssa_plugins::stages::fields::apply_rules(rules, document, &mut event);
    }

    // The identity, last. A rule may have replaced the URL with the page's
    // canonical one; either way what is stored is the canonical spelling.
    match text(Kind::Url, Some(&event.url)) {
        Some(url) => event.url = url,
        None => {
            tracing::debug!(title = %event.title, "an item with no usable url is not an event");
            return None;
        }
    }
    Some(event)
}
