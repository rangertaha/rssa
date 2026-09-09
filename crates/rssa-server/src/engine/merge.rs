//! The Merge task.
//!
//! In the architecture sketch a URI fans out to an RSS parser and an HTML
//! parser, each producing its own items, and both arrows converge on a single
//! `MERGE` node before anything downstream. This is that node.
//!
//! It exists because the two downloaders see the *same stories* through
//! different windows: the feed gives clean metadata and a truncated summary,
//! the scraper gives the full body but a messier title. Storing both would be
//! wrong, and picking one would throw away what the other knew. So the merge
//! collects every downloader's result for one run, groups items by identity,
//! and folds each group into one item that keeps the best of each field and
//! records which downloaders contributed.
//!
//! It is a task rather than a pipeline stage because it must join *across*
//! downloader results, which a stage — handed one batch at a time — cannot see.

use chrono::Utc;
use rssa_core::bus::{DownloadResult, Event, EventBus, SchedulerCmd};
use rssa_core::entity::PropertyValue;
use rssa_core::model::Object;
use rssa_core::model::{DomainId, RawItem, RunStatus, UriId};
use rssa_core::plugin::{Batch, BatchStats};
use std::collections::BTreeMap;
use std::collections::HashMap;
use tokio::sync::mpsc;
use uuid::Uuid;

/// Results accumulated for one run, until every downloader has reported.
struct Pending {
    uri: UriId,
    domain: DomainId,
    expected: usize,
    /// How many downloaders have reported, whatever they reported.
    ///
    /// Counted separately from `contributions` because a downloader can report
    /// *nothing* — a 304, or a feed with no entries — and that is the normal
    /// steady state of a polled feed. Completing on `contributions.len()` would
    /// leave those runs open forever and leak an entry per poll.
    reported: usize,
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

/// Run the merge task until its input closes or it is cancelled.
/// Run the merge task.
///
/// It is given only what it sends to — its output channel and the event bus —
/// rather than the whole `Channels`. Handing it the full set would give it a
/// sender to its own input, which would make the input-closed shutdown path
/// unreachable.
pub async fn run(
    mut results: mpsc::Receiver<DownloadResult>,
    merged: mpsc::Sender<Batch>,
    commands: mpsc::Sender<SchedulerCmd>,
    events: EventBus,
    store: rssa_store::Store,
    // Whether discovery may track what it finds — see
    // `discovery_downloader_enabled`.
    discovery_enabled: bool,
    // Whether push is usable. When it is not, a declared hub is not written
    // down at all: a `subscription` row nothing will ever act on is a record
    // that reads as "we are subscribed to this" and means nothing.
    websub_enabled: bool,
) {
    let mut pending: HashMap<Uuid, Pending> = HashMap::new();

    loop {
        // Exits when the input CLOSES, not when the token is cancelled.
        //
        // The download lane deliberately waits for its in-flight fetches before
        // returning, and returning is what drops the last `results` sender. A
        // fetch outstanding at SIGTERM therefore reports AFTER cancellation —
        // so leaving on the token discarded precisely the results the shutdown
        // path exists to preserve, and the run row stayed open forever.
        //
        // `serve` caps the whole drain, so this cannot hang the process.
        let Some(result) = results.recv().await else {
            break;
        };

        let run_id = result.run_id;
        let entry = pending.entry(run_id).or_insert_with(|| Pending {
            uri: result.uri.clone(),
            domain: result.domain.clone(),
            expected: result.expected,
            reported: 0,
            contributions: Vec::new(),
            errors: Vec::new(),
            all_cancelled: true,
            all_transient: true,
            all_ours: true,
            any_not_modified: false,
            started: std::time::Instant::now(),
        });

        entry.reported += 1;

        match result.outcome {
            Ok(fetched) => {
                if fetched.not_modified {
                    entry.any_not_modified = true;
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
                    if let Err(e) = adopt_title(&store, &result.uri, title).await {
                        tracing::debug!(source = %result.uri, "could not store the title: {e}");
                    }
                }

                // Store the HTTP validators so the next fetch of this URI can
                // be conditional. This task is the only one that sees them.
                if fetched.cache.etag.is_some() || fetched.cache.last_modified.is_some() {
                    if let Err(e) = store
                        .uris()
                        .set_cache_hints(
                            &result.uri,
                            fetched.cache.etag.clone(),
                            fetched.cache.last_modified.clone(),
                        )
                        .await
                    {
                        tracing::debug!(source = %result.uri, "could not store validators: {e}");
                    }
                }
                // A hub the feed declares is written down and nothing more.
                // Subscribing means a POST to a third party, and this lane sits
                // between a schedule firing and an article being stored — the
                // one place in the system that must not wait on somebody else's
                // server. The websub task picks the row up on its own cadence.
                if let Some(push) = &fetched.push {
                    if websub_enabled {
                        record_hub(&store, &result.uri, push).await;
                    }
                }

                // URIs the downloader found beneath this one become child
                // sources, which is what grows the DOMAIN -> URI -> URI chain
                // and makes `rssa feed scan` do anything.
                if !fetched.discovered.is_empty() && discovery_enabled {
                    register_discovered(
                        &store,
                        &commands,
                        &events,
                        &result.uri,
                        &fetched.discovered,
                    )
                    .await;
                }

                if !fetched.items.is_empty() {
                    entry.contributions.push((result.downloader, fetched.items));
                }
            }
            Err(e) => {
                // A run counts as permanently broken only when nothing that
                // failed might succeed next time.
                entry.all_cancelled &= e.cancelled;
                entry.all_transient &= e.transient;
                entry.all_ours &= e.fault == rssa_core::bus::Fault::Ours;
                entry
                    .errors
                    .push(format!("{}: {}", result.downloader, e.message));
            }
        }

        if entry.reported < entry.expected {
            continue;
        }

        let Pending {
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
            ..
        } = pending.remove(&run_id).expect("just inserted");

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
        let mut items = merge(contributions, &source, &domain);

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
            apply_site_language(&store, &domain, &mut items).await;
        }
        let merged_count = found.saturating_sub(items.len() as u64);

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
                    merged: merged_count,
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
            continue;
        }

        let mut batch = Batch::new(run_id, source, items);
        batch.stats.found = found;
        batch.stats.merged = merged_count;
        // A downloader failed but another produced items, so the run is not a
        // failure — and it is not clean either. Carried on the batch so the
        // exporter's `RunFinished` can say so; dropping it here reported a
        // publisher who had removed their RSS endpoint as perfectly healthy,
        // for ever, because `record_success` clears `last_error`. A cancelled
        // fetch is left out: we stopped it, so it is not the URI's fault.
        batch.partial_error = (!errors.is_empty() && !all_cancelled)
            .then(|| format!("some downloaders failed: {}", errors.join("; ")));

        if merged.send(batch).await.is_err() {
            break; // pipeline gone; we are shutting down
        }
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

/// Fold every downloader's items for one run into one set.
///
/// Grouping is by the strongest identity available before normalization: the
/// URL, else the feed's guid, else the lowercased title. Items in a group are
/// folded field by field, preferring the richer value.
pub fn merge(
    contributions: Vec<(String, Vec<RawItem>)>,
    source: &UriId,
    domain: &DomainId,
) -> Vec<Object> {
    let now = Utc::now();
    // Insertion-ordered, so the output does not shuffle between runs.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Object> = HashMap::new();

    for (downloader, raws) in contributions {
        for raw in raws {
            let key = identity(&raw);
            match groups.get_mut(&key) {
                Some(existing) => {
                    fold(existing, raw);
                    if !existing.provenance.contains(&downloader) {
                        existing.provenance.push(downloader.clone());
                    }
                }
                None => {
                    order.push(key.clone());
                    let mut item = to_object(raw, source, domain, now);
                    item.provenance.push(downloader.clone());
                    groups.insert(key, item);
                }
            }
        }
    }

    order
        .into_iter()
        .filter_map(|k| groups.remove(&k))
        .collect()
}

/// The key two downloaders must agree on for their items to merge.
fn identity(raw: &RawItem) -> String {
    if let Some(url) = raw.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        // Compare without a fragment or trailing slash, so the feed's link and
        // the scraper's href match even before the `normalize` stage runs.
        let trimmed = url.split('#').next().unwrap_or(url);
        return format!("u\x1f{}", trimmed.trim_end_matches('/'));
    }
    if let Some(guid) = raw.guid.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        return format!("g\x1f{guid}");
    }
    format!(
        "t\x1f{}",
        raw.title.as_deref().unwrap_or("").trim().to_lowercase()
    )
}

/// Merge one raw item into an item already in the group.
///
/// The rule is "prefer the richer value": a longer body beats a truncated one,
/// a present field beats an absent one, the earliest publication date wins
/// because that is when the story actually appeared.
fn fold(object: &mut Object, raw: RawItem) {
    /// Take the new value when it is longer AND what is there looks cut off.
    ///
    /// This is the whole point of running a scraper alongside a feed: the feed
    /// truncates the body and the scraper does not.
    ///
    /// The truncation check is not optional, and leaving it out here was a real
    /// divergence. `Objects::upsert` folds through
    /// `rssa_core::merge::merge_properties`, whose `Policy::Longer` replaces
    /// only when the incumbent shows the marks of truncation — and both that
    /// function and this file's callers describe the two as ONE policy, "so two
    /// contributions combine the same way whether they meet in one run or a
    /// week apart". They did not: within a batch, plain "longest wins" let an
    /// HTML scrape carrying the nav and the related-stories rail overwrite a
    /// complete `<content:encoded>` body, while the identical pair meeting at
    /// the store one run later kept the feed's text.
    ///
    /// It calls the shared predicate rather than restating it, because a second
    /// copy of "does this look truncated" is a second copy that will drift.
    fn prefer_longer(object: &mut Object, name: &str, candidate: Option<String>) {
        let Some(candidate) = candidate.filter(|c| !c.trim().is_empty()) else {
            return;
        };
        match object.text(name) {
            None => object.set_text(name, candidate),
            Some(existing) if existing.trim().is_empty() => object.set_text(name, candidate),
            Some(existing) => {
                if candidate.len() > existing.len() && rssa_core::merge::looks_truncated(existing) {
                    object.set_text(name, candidate);
                }
            }
        }
    }

    /// Take the new value only when there is nothing there.
    fn fill_if_absent(object: &mut Object, name: &str, candidate: Option<String>) {
        let Some(candidate) = candidate.filter(|c| !c.trim().is_empty()) else {
            return;
        };
        if object.text(name).is_none_or(|e| e.trim().is_empty()) {
            object.set_text(name, candidate);
        }
    }

    fill_if_absent(object, "title", raw.title);
    prefer_longer(object, "summary", raw.summary);
    prefer_longer(object, "content", raw.content);
    let image = lead_image(&raw.media);
    let modified = modified_at(raw.published, raw.updated);

    fill_if_absent(object, "author", raw.author);
    fill_if_absent(object, "guid", raw.guid);
    fill_if_absent(object, "image", image);

    // The LATEST modification wins, which is the opposite of the rule for
    // publication below and for the same reason: publication is when the story
    // appeared and cannot move, while a modification is the most recent time
    // anybody changed it.
    if let Some(modified) = modified.and_then(|m| chrono::DateTime::parse_from_rfc3339(&m).ok()) {
        let modified = modified.with_timezone(&Utc);
        let winner = match object
            .text("modified_at")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
        {
            Some(existing) => existing.max(modified),
            None => modified,
        };
        object.set_text("modified_at", winner.to_rfc3339());
    }

    // The EARLIEST publication date wins, because that is when the story
    // actually appeared — a second downloader seeing it later has not moved it.
    if let Some(published) = raw.published {
        let existing = object
            .text("published_at")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc));
        let winner = match existing {
            Some(existing) => existing.min(published),
            None => published,
        };
        object.set_text("published_at", winner.to_rfc3339());
    }

    if !raw.categories.is_empty() {
        let mut categories: Vec<String> = match object.properties.get("categories") {
            Some(PropertyValue::List(values)) => values
                .iter()
                .filter_map(|v| match v {
                    PropertyValue::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        for category in raw.categories {
            if !category.trim().is_empty() && !categories.contains(&category) {
                categories.push(category);
            }
        }
        object.properties.insert(
            "categories".to_string(),
            PropertyValue::List(categories.into_iter().map(PropertyValue::Text).collect()),
        );
    }

    // Media rides in `extra`: it is structured, undeclared, and nothing
    // searches it. Union by url, so two downloaders reporting the same
    // enclosure do not double it.
    if !raw.media.is_empty() {
        let mut media: Vec<serde_json::Value> = object
            .extra
            .get("media")
            .and_then(|m| m.as_array().cloned())
            .unwrap_or_default();
        for candidate in raw.media {
            let Ok(candidate) = serde_json::to_value(&candidate) else {
                continue;
            };
            let url = candidate.get("url").and_then(|u| u.as_str());
            let already = media
                .iter()
                .any(|m| url.is_some() && m.get("url").and_then(|u| u.as_str()) == url);
            if !already {
                media.push(candidate);
            }
        }
        object
            .extra
            .insert("media".to_string(), serde_json::Value::Array(media));
    }

    for (k, v) in raw.extra {
        object.extra.entry(k).or_insert(v);
    }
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

/// A downloader's raw item becomes an article object.
///
/// The single place a `RawItem` turns into something the rest of the system
/// stores, which is what made replacing `Item` tractable at all.
///
/// # Not built through the catalog here
///
/// This produces an `Object` directly rather than a `TypedObject`, because the
/// pipeline still has to run: `fingerprint` sets the key, `normalize` rewrites
/// the text, `fields` may replace properties outright. Validating now would
/// check a half-made thing. The catalog gate is at the STORE, which is the
/// last point where anything can be written and therefore the only one where
/// the check has to hold.
///
/// `media` and anything a plugin added stay in `extra`: they are not declared
/// properties, and `extra` is exactly the untyped scratch space for values the
/// catalog does not describe.
/// `to_object` with the crawl’s context stubbed out, for tests.
///
/// The mapping from a feed item to an article is what these assert, and a URI
/// id, a domain id and a clock are three things a test would have to invent to
/// reach it — inventions that then read as part of what is being tested.
pub fn object_for_test(raw: RawItem) -> Object {
    to_object(
        raw,
        &UriId::new("u"),
        &DomainId::new("d"),
        chrono::Utc::now(),
    )
}

fn to_object(raw: RawItem, uri: &UriId, domain: &DomainId, now: chrono::DateTime<Utc>) -> Object {
    let image = lead_image(&raw.media);
    let modified = modified_at(raw.published, raw.updated);
    let mut properties: BTreeMap<String, PropertyValue> = BTreeMap::new();
    let mut set = |name: &str, value: Option<String>| {
        if let Some(value) = value {
            if !value.is_empty() {
                properties.insert(name.to_string(), PropertyValue::Text(value));
            }
        }
    };

    set("title", raw.title);
    set("url", raw.url);
    set("summary", raw.summary);
    set("content", raw.content);
    set("author", raw.author);
    set("guid", raw.guid);
    set("image", image);
    set("modified_at", modified);
    set(
        "published_at",
        raw.published.or(raw.updated).map(|d| d.to_rfc3339()),
    );
    if !raw.categories.is_empty() {
        properties.insert(
            "categories".to_string(),
            PropertyValue::List(
                raw.categories
                    .into_iter()
                    .map(PropertyValue::Text)
                    .collect(),
            ),
        );
    }

    let mut extra = raw.extra;
    if !raw.media.is_empty() {
        if let Ok(media) = serde_json::to_value(&raw.media) {
            extra.insert("media".to_string(), media);
        }
    }

    Object {
        id: None,
        kind: "article".to_string(),
        // Filled in by the `fingerprint` stage, and unique in the database.
        key: String::new(),
        uri: uri.clone(),
        domain: domain.clone(),
        properties,
        property_source: BTreeMap::new(),
        fetched_at: now,
        topics: Vec::new(),
        provenance: Vec::new(),
        read: false,
        starred: false,
        extra,
    }
}

#[cfg(test)]
mod fold_tests {
    //! The merge lane and the store must fold the same way.
    //!
    //! Two contributions for one story can meet in two places: in the lane,
    //! when a URI names several downloaders and they finish in the same run;
    //! or at the store, when a later run's contribution is folded into the
    //! stored object by `Objects::upsert`. `upsert`'s doc says they are the
    //! same policy, "so two contributions combine the same way whether they
    //! meet in one run or a week apart".
    //!
    //! They were not. The store went through `rssa_core::merge`, whose
    //! `Policy::Longer` replaces only when the incumbent looks truncated; the
    //! lane had a private `prefer_longer` that was plain "longest wins". So a
    //! feed and an HTML scrape of the same article produced one object when
    //! they arrived together and a different one when they did not.

    use super::fold;
    use rssa_core::model::{Object, RawItem};

    /// The clean body a feed's `<content:encoded>` carries.
    const CLEAN: &str = "The council met on Tuesday to discuss the proposal, which \
                         would rezone the eastern quarter for housing.";

    /// The same article scraped from the page, with the furniture attached.
    const WITH_FURNITURE: &str = "Skip to content. Menu. Search. The council met on \
                                  Tuesday to discuss the proposal, which would rezone \
                                  the eastern quarter for housing. Related stories. \
                                  Sign up for our newsletter. Cookie notice.";

    fn article(content: &str) -> Object {
        let mut object = Object::empty("article");
        object.set_text("content", content.to_string());
        object
    }

    fn contribution(content: &str) -> RawItem {
        RawItem {
            content: Some(content.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn a_longer_scrape_does_not_replace_a_complete_body() {
        // "Longest wins" traded the good text for the furniture on every feed
        // that ships full content — which is most of the ones worth crawling.
        let mut object = article(CLEAN);
        fold(&mut object, contribution(WITH_FURNITURE));
        assert_eq!(
            object.text("content"),
            Some(CLEAN),
            "the feed's complete body must survive an HTML scrape of the same \
             article that is longer only because it carries the nav"
        );
    }

    #[test]
    fn a_longer_body_still_replaces_a_truncated_one() {
        // The reason `prefer_longer` exists at all, and it must still work:
        // a feed teaser stopping mid-sentence is what the page's text is for.
        let teaser = "The council met on Tuesday to discuss the proposal, which would";
        let mut object = article(teaser);
        fold(&mut object, contribution(CLEAN));
        assert_eq!(object.text("content"), Some(CLEAN));
    }

    #[test]
    fn a_body_arrives_when_there_was_none() {
        let mut object = Object::empty("article");
        fold(&mut object, contribution(CLEAN));
        assert_eq!(object.text("content"), Some(CLEAN));
    }
}
