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
use rssa_core::model::{DomainId, Item, RawItem, RunStatus, SourceId};
use rssa_core::plugin::{Batch, BatchStats};
use std::collections::HashMap;
use tokio::sync::mpsc;
use uuid::Uuid;

/// Results accumulated for one run, until every downloader has reported.
struct Pending {
    source: SourceId,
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
    /// publisher's fault reaches the source's health and its backoff.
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
            source: result.source.clone(),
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
                // read it, so a source's title was only ever what a human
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
                    if let Err(e) = adopt_title(&store, &result.source, title).await {
                        tracing::debug!(source = %result.source, "could not store the title: {e}");
                    }
                }

                // Store the HTTP validators so the next fetch of this source can
                // be conditional. This task is the only one that sees them.
                if fetched.cache.etag.is_some() || fetched.cache.last_modified.is_some() {
                    if let Err(e) = store
                        .sources()
                        .set_cache_hints(
                            &result.source,
                            fetched.cache.etag.clone(),
                            fetched.cache.last_modified.clone(),
                        )
                        .await
                    {
                        tracing::debug!(source = %result.source, "could not store validators: {e}");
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
                        &result.source,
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
            source,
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
        // The difference decides whether the run is the source's failure, and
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
        let items = merge(contributions, &source, &domain);
        let merged_count = found.saturating_sub(items.len() as u64);

        // Nothing to process: report the run and move on without troubling the
        // pipeline. An unchanged feed takes this path on almost every poll.
        if items.is_empty() {
            let status = if !errors.is_empty() && all_cancelled {
                // We stopped it, so it is not the source's failure.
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
                source,
                status,
                stats: BatchStats {
                    found,
                    merged: merged_count,
                    ..Default::default()
                },
                elapsed_ms: started.elapsed().as_millis() as u64,
                // Reported either way: a partial failure that does not fail the
                // run still has to reach the source's record, or `record_success`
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
        // fetch is left out: we stopped it, so it is not the source's fault.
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
    source: &SourceId,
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

    let Some(existing) = store.sources().get(source).await? else {
        return Ok(());
    };
    if existing.title.is_some() {
        return Ok(());
    }

    store
        .sources()
        .update(
            source,
            rssa_store::repo::SourceUpdate {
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
pub fn discovery_downloader_enabled(config: &rssa_core::config::Config) -> bool {
    config.downloader_enabled(crate::DISCOVERED_DOWNLOADER)
}

async fn register_discovered(
    store: &rssa_store::Store,
    commands: &mpsc::Sender<SchedulerCmd>,
    events: &EventBus,
    parent_id: &SourceId,
    discovered: &[url::Url],
) {
    let Ok(Some(parent)) = store.sources().get(parent_id).await else {
        return;
    };
    for url in discovered.iter().take(MAX_DISCOVERED_PER_RUN) {
        match store.sources().by_url(url).await {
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
        // judgement now, and `Sources::create` takes nothing else.
        let fetchable = match rssa_core::model::FetchableUrl::of(url) {
            Ok(url) => url,
            Err(e) => {
                tracing::debug!(%url, "ignoring a discovered URI: {e}");
                continue;
            }
        };

        let created = store
            .sources()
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
                events.publish(Event::SourceDiscovered {
                    source: source.id.clone(),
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

/// Fold every downloader's items for one run into one set.
///
/// Grouping is by the strongest identity available before normalization: the
/// URL, else the feed's guid, else the lowercased title. Items in a group are
/// folded field by field, preferring the richer value.
pub fn merge(
    contributions: Vec<(String, Vec<RawItem>)>,
    source: &SourceId,
    domain: &DomainId,
) -> Vec<Item> {
    let now = Utc::now();
    // Insertion-ordered, so the output does not shuffle between runs.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Item> = HashMap::new();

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
                    let mut item = to_item(raw, source, domain, now);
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
fn fold(item: &mut Item, raw: RawItem) {
    if let Some(title) = raw.title.filter(|t| !t.trim().is_empty()) {
        if item.title.trim().is_empty() {
            item.title = title;
        }
    }

    if let Some(summary) = raw.summary.filter(|s| !s.trim().is_empty()) {
        if item
            .summary
            .as_ref()
            .is_none_or(|existing| existing.len() < summary.len())
        {
            item.summary = Some(summary);
        }
    }

    // The whole point of running a scraper alongside a feed: the feed truncates
    // the body and the scraper does not.
    if let Some(content) = raw.content.filter(|c| !c.trim().is_empty()) {
        if item
            .content
            .as_ref()
            .is_none_or(|existing| existing.len() < content.len())
        {
            item.content = Some(content);
        }
    }

    if item.author.is_none() {
        item.author = raw.author.filter(|a| !a.trim().is_empty());
    }
    if item.guid.is_none() {
        item.guid = raw.guid.filter(|g| !g.trim().is_empty());
    }

    if let Some(published) = raw.published {
        item.published_at = Some(match item.published_at {
            Some(existing) => existing.min(published),
            None => published,
        });
    }

    for category in raw.categories {
        if !category.trim().is_empty() && !item.categories.contains(&category) {
            item.categories.push(category);
        }
    }
    for media in raw.media {
        if !item.media.iter().any(|m| m.url == media.url) {
            item.media.push(media);
        }
    }
    for (k, v) in raw.extra {
        item.extra.entry(k).or_insert(v);
    }
}

fn to_item(raw: RawItem, source: &SourceId, domain: &DomainId, now: chrono::DateTime<Utc>) -> Item {
    Item {
        id: None,
        source: source.clone(),
        domain: domain.clone(),
        url: raw.url.unwrap_or_default(),
        guid: raw.guid,
        // Filled in by the `fingerprint` stage.
        fingerprint: String::new(),
        title: raw.title.unwrap_or_default(),
        summary: raw.summary,
        content: raw.content,
        author: raw.author,
        lang: None,
        published_at: raw.published.or(raw.updated),
        fetched_at: now,
        categories: raw.categories,
        topics: Vec::new(),
        media: raw.media,
        provenance: Vec::new(),
        read: false,
        starred: false,
        extra: raw.extra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rssa_core::bus::{capacity, Capacities, DownloadError};
    use rssa_core::plugin::Fetched;

    /// Drive the merge task with `results` and collect what it emits.
    ///
    /// The task is stopped by closing its input, which is also how the engine
    /// shuts it down, so the test exercises the real termination path.
    pub(super) async fn drive(
        results: Vec<DownloadResult>,
    ) -> (Vec<Batch>, Vec<rssa_core::bus::Event>) {
        let (channels, mut receivers) = rssa_core::bus::channels(Capacities::default());
        let mut events = channels.events.subscribe();
        let store = rssa_store::Store::memory().await.unwrap();

        let task = tokio::spawn(super::run(
            receivers.results,
            channels.merged.clone(),
            channels.commands.clone(),
            channels.events.clone(),
            store,
            true,
        ));

        for result in results {
            channels.results.send(result).await.unwrap();
        }
        // The task holds no sender to its own input, so this closes it.
        drop(channels.results);

        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the merge task must stop when its input closes")
            .expect("the merge task must not panic");

        let mut batches = Vec::new();
        receivers.merged.close();
        while let Ok(batch) = receivers.merged.try_recv() {
            batches.push(batch);
        }
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            seen.push(event);
        }
        let _ = capacity::EVENTS;
        (batches, seen)
    }

    pub(super) fn result(
        run_id: Uuid,
        downloader: &str,
        expected: usize,
        outcome: Result<Fetched, DownloadError>,
    ) -> DownloadResult {
        DownloadResult {
            run_id,
            source: SourceId::new("s1"),
            domain: DomainId::new("d1"),
            downloader: downloader.to_string(),
            expected,
            outcome,
        }
    }

    #[tokio::test]
    async fn a_downloader_failing_beside_one_that_works_is_still_reported() {
        // The errors a run collected were read only on the empty-batch path. If
        // ANY downloader produced items, they were dropped: the batch went to
        // the exporters, which published `RunFinished { status: Ok, error: None
        // }`, and the bookkeeper's `record_success` then cleared the source's
        // `failure_count` and `last_error`.
        //
        // A publisher who removes their RSS endpoint while their HTML page goes
        // on working therefore produced a source that looked perfectly healthy,
        // for ever, with half of every fetch failing and no operator ever told.
        let run_id = Uuid::new_v4();
        let working = Fetched::items(vec![RawItem {
            url: Some("https://example.com/a".into()),
            title: Some("A".into()),
            ..Default::default()
        }]);

        let (batches, _) = drive(vec![
            result(
                run_id,
                "feed",
                2,
                Err(DownloadError {
                    message: "not a parseable feed".into(),
                    transient: false,
                    cancelled: false,
                    fault: Default::default(),
                }),
            ),
            result(run_id, "html", 2, Ok(working)),
        ])
        .await;

        assert_eq!(batches.len(), 1, "the items that were fetched are kept");
        let reported = batches[0]
            .partial_error
            .as_deref()
            .expect("a run that half failed must say so");
        assert!(
            reported.contains("not a parseable feed"),
            "and must name what failed, or the note is no use to anyone: \
             {reported}"
        );
    }

    #[tokio::test]
    async fn a_cancelled_downloader_beside_one_that_works_is_not_reported_as_a_fault() {
        // Cancellation is our doing, not the publisher's. Reporting it as a
        // partial failure would leave `last_error` set on a healthy feed after
        // every restart.
        let run_id = Uuid::new_v4();
        let working = Fetched::items(vec![RawItem {
            url: Some("https://example.com/a".into()),
            title: Some("A".into()),
            ..Default::default()
        }]);

        let (batches, _) = drive(vec![
            result(
                run_id,
                "feed",
                2,
                Err(DownloadError {
                    message: "cancelled".into(),
                    transient: true,
                    cancelled: true,
                    fault: Default::default(),
                }),
            ),
            result(run_id, "html", 2, Ok(working)),
        ])
        .await;

        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0].partial_error, None,
            "a fetch we stopped ourselves is not the source's fault"
        );
    }

    #[tokio::test]
    async fn a_not_modified_response_completes_the_run_rather_than_hanging() {
        // The steady state of any polled feed. If this did not complete, the
        // run would stay open forever and the pending map would grow on every
        // poll of every feed.
        let run_id = Uuid::new_v4();
        let (batches, events) =
            drive(vec![result(run_id, "feed", 1, Ok(Fetched::not_modified()))]).await;

        assert!(batches.is_empty(), "nothing new means nothing to pipeline");
        assert!(
            events.iter().any(|e| matches!(
                e,
                rssa_core::bus::Event::RunFinished {
                    status: RunStatus::Unchanged,
                    ..
                }
            )),
            "the run must be reported as unchanged: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_downloader_returning_an_empty_feed_still_completes_the_run() {
        let run_id = Uuid::new_v4();
        let (_, events) = drive(vec![result(run_id, "feed", 1, Ok(Fetched::default()))]).await;
        assert!(events
            .iter()
            .any(|e| matches!(e, rssa_core::bus::Event::RunFinished { .. })));
    }

    #[tokio::test]
    async fn a_failing_downloader_completes_the_run_as_failed() {
        let run_id = Uuid::new_v4();
        let (_, events) = drive(vec![result(
            run_id,
            "feed",
            1,
            Err(DownloadError {
                message: "connection refused".into(),
                transient: true,
                cancelled: false,
                fault: Default::default(),
            }),
        )])
        .await;

        assert!(
            events.iter().any(|e| matches!(
                e,
                rssa_core::bus::Event::RunFinished {
                    status: RunStatus::Failed,
                    ..
                }
            )),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn the_run_waits_for_every_downloader_before_emitting() {
        let run_id = Uuid::new_v4();

        // Two downloaders expected; one reports nothing, the other reports an
        // item. The batch must contain the item, and must be emitted once.
        let with_item = Fetched::items(vec![RawItem {
            url: Some("https://example.com/a".into()),
            title: Some("A".into()),
            ..Default::default()
        }]);

        let (batches, _) = drive(vec![
            result(run_id, "feed", 2, Ok(Fetched::not_modified())),
            result(run_id, "html", 2, Ok(with_item)),
        ])
        .await;

        assert_eq!(batches.len(), 1, "exactly one batch for one run");
        assert_eq!(batches[0].items.len(), 1);
        assert_eq!(batches[0].items[0].provenance, vec!["html"]);
    }

    #[tokio::test]
    async fn two_concurrent_runs_do_not_bleed_into_each_other() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();

        let item = |url: &str| {
            Fetched::items(vec![RawItem {
                url: Some(url.into()),
                title: Some("T".into()),
                ..Default::default()
            }])
        };

        let (batches, _) = drive(vec![
            result(a, "feed", 1, Ok(item("https://example.com/a"))),
            result(b, "feed", 1, Ok(item("https://example.com/b"))),
        ])
        .await;

        assert_eq!(batches.len(), 2);
        assert_ne!(batches[0].run_id, batches[1].run_id);
    }

    fn raw(url: Option<&str>, title: &str) -> RawItem {
        RawItem {
            url: url.map(str::to_owned),
            title: Some(title.to_string()),
            ..Default::default()
        }
    }

    fn merged(contributions: Vec<(&str, Vec<RawItem>)>) -> Vec<Item> {
        merge(
            contributions
                .into_iter()
                .map(|(d, i)| (d.to_string(), i))
                .collect(),
            &SourceId::new("s1"),
            &DomainId::new("d1"),
        )
    }

    #[test]
    fn one_story_seen_by_two_downloaders_becomes_one_item() {
        // The MERGE node from the diagram, in its simplest form.
        let items = merged(vec![
            ("feed", vec![raw(Some("https://example.com/a"), "A story")]),
            ("html", vec![raw(Some("https://example.com/a"), "A story")]),
        ]);

        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].provenance,
            vec!["feed", "html"],
            "both contributors are recorded"
        );
    }

    #[test]
    fn the_merge_keeps_the_fuller_body_and_the_present_metadata() {
        // The feed truncates the body but knows the author; the scraper has the
        // whole article but no byline. The merged item has both.
        let mut from_feed = raw(Some("https://example.com/a"), "A story");
        from_feed.summary = Some("Short teaser".into());
        from_feed.content = Some("Truncated…".into());
        from_feed.author = Some("Ada Lovelace".into());

        let mut from_html = raw(Some("https://example.com/a"), "A story");
        from_html.content = Some("The full article body, considerably longer.".into());

        let items = merged(vec![("feed", vec![from_feed]), ("html", vec![from_html])]);

        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].content.as_deref(),
            Some("The full article body, considerably longer.")
        );
        assert_eq!(items[0].author.as_deref(), Some("Ada Lovelace"));
        assert_eq!(items[0].summary.as_deref(), Some("Short teaser"));
    }

    #[test]
    fn the_order_of_contributors_does_not_change_the_result() {
        let mut short = raw(Some("https://example.com/a"), "A");
        short.content = Some("short".into());
        let mut long = raw(Some("https://example.com/a"), "A");
        long.content = Some("a much longer body".into());

        let a = merged(vec![
            ("feed", vec![short.clone()]),
            ("html", vec![long.clone()]),
        ]);
        let b = merged(vec![("html", vec![long]), ("feed", vec![short])]);
        assert_eq!(
            a[0].content, b[0].content,
            "the fuller body wins either way"
        );
    }

    #[test]
    fn urls_differing_only_by_fragment_or_trailing_slash_merge() {
        let items = merged(vec![
            ("feed", vec![raw(Some("https://example.com/a/"), "A")]),
            (
                "html",
                vec![raw(Some("https://example.com/a#comments"), "A")],
            ),
        ]);
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn different_stories_are_not_merged() {
        let items = merged(vec![(
            "feed",
            vec![
                raw(Some("https://example.com/a"), "A"),
                raw(Some("https://example.com/b"), "B"),
            ],
        )]);
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn items_without_urls_fall_back_to_guid_then_title() {
        let mut with_guid = raw(None, "Same title");
        with_guid.guid = Some("guid-1".into());
        let mut same_guid = raw(None, "Different title");
        same_guid.guid = Some("guid-1".into());

        let items = merged(vec![("feed", vec![with_guid]), ("html", vec![same_guid])]);
        assert_eq!(items.len(), 1, "a shared guid identifies one story");

        let by_title = merged(vec![
            ("feed", vec![raw(None, "Shared headline")]),
            ("html", vec![raw(None, "shared headline")]),
        ]);
        assert_eq!(by_title.len(), 1, "title matching is case-insensitive");
    }

    #[test]
    fn the_earliest_publication_date_wins() {
        let early = Utc::now() - chrono::Duration::hours(6);
        let late = Utc::now();

        let mut a = raw(Some("https://example.com/a"), "A");
        a.published = Some(late);
        let mut b = raw(Some("https://example.com/a"), "A");
        b.published = Some(early);

        let items = merged(vec![("feed", vec![a]), ("html", vec![b])]);
        assert_eq!(items[0].published_at, Some(early));
    }

    #[test]
    fn categories_and_media_are_unioned_without_duplicates() {
        use rssa_core::model::{Media, MediaKind};

        let mut a = raw(Some("https://example.com/a"), "A");
        a.categories = vec!["tech".into(), "news".into()];
        a.media = vec![Media {
            url: "https://example.com/i.png".into(),
            mime: None,
            length: None,
            kind: MediaKind::Image,
        }];

        let mut b = raw(Some("https://example.com/a"), "A");
        b.categories = vec!["news".into(), "science".into()];
        b.media = a.media.clone();

        let items = merged(vec![("feed", vec![a]), ("html", vec![b])]);
        assert_eq!(items[0].categories, vec!["tech", "news", "science"]);
        assert_eq!(
            items[0].media.len(),
            1,
            "the same media URL is not added twice"
        );
    }

    #[test]
    fn output_order_is_stable_across_runs() {
        let contributions = || {
            vec![(
                "feed",
                vec![
                    raw(Some("https://example.com/c"), "C"),
                    raw(Some("https://example.com/a"), "A"),
                    raw(Some("https://example.com/b"), "B"),
                ],
            )]
        };
        let first: Vec<String> = merged(contributions())
            .iter()
            .map(|i| i.url.clone())
            .collect();
        let second: Vec<String> = merged(contributions())
            .iter()
            .map(|i| i.url.clone())
            .collect();
        assert_eq!(first, second);
        assert_eq!(
            first[0], "https://example.com/c",
            "input order is preserved"
        );
    }

    #[test]
    fn a_single_downloader_still_records_its_provenance() {
        let items = merged(vec![(
            "feed",
            vec![raw(Some("https://example.com/a"), "A")],
        )]);
        assert_eq!(items[0].provenance, vec!["feed"]);
    }
}

#[cfg(test)]
mod partial_failure_tests {
    use super::tests::{drive, result};

    /// One downloader failing does not fail the run when another answered.
    ///
    /// The arrangement this lane exists for: `-d feed -d html`, where the
    /// publisher has removed `/feed.xml` and the page still works. On any poll
    /// where the page answers 304 — the steady state between publications —
    /// there are no items AND one error, and the run used to be recorded
    /// `Failed`. The source was charged a permanent failure, the backoff put it
    /// out of reach for about an hour, and the downloader that was WORKING
    /// stopped being polled, so its items were genuinely missed. The feed then
    /// flapped between `ok` and `backoff` for ever.
    #[tokio::test]
    async fn a_304_alongside_a_dead_downloader_is_not_a_failed_run() {
        let run_id = uuid::Uuid::new_v4();
        let (_batches, events) = drive(vec![
            result(
                run_id,
                "feed",
                2,
                Err(rssa_core::bus::DownloadError {
                    message: "404".into(),
                    transient: false,
                    cancelled: false,
                    fault: Default::default(),
                }),
            ),
            result(
                run_id,
                "html",
                2,
                Ok(rssa_core::plugin::Fetched::not_modified()),
            ),
        ])
        .await;

        let finished = events
            .iter()
            .find_map(|e| match e {
                rssa_core::bus::Event::RunFinished {
                    status,
                    error,
                    transient,
                    ..
                } => Some((*status, error.clone(), *transient)),
                _ => None,
            })
            .expect("the run must be closed");

        let (status, error, _transient) = finished;
        assert_ne!(
            status,
            rssa_core::model::RunStatus::Failed,
            "one dead downloader out of two, with the other answering 304, is \
             not a failed run — recording it as one backs the source off and \
             stops polling the downloader that works"
        );
        let error = error.expect("but the dead downloader must still be reported");
        assert!(
            error.contains("404"),
            "or `record_success` clears `last_error` and the publisher who \
             removed one of two endpoints looks healthy for ever: {error}"
        );
    }

    /// Every downloader failing IS the source's failure.
    #[tokio::test]
    async fn a_run_where_everything_failed_is_still_failed() {
        let run_id = uuid::Uuid::new_v4();
        let (_batches, events) = drive(vec![result(
            run_id,
            "feed",
            1,
            Err(rssa_core::bus::DownloadError {
                message: "404".into(),
                transient: false,
                cancelled: false,
                fault: Default::default(),
            }),
        )])
        .await;

        let status = events
            .iter()
            .find_map(|e| match e {
                rssa_core::bus::Event::RunFinished { status, .. } => Some(*status),
                _ => None,
            })
            .expect("the run must be closed");
        assert_eq!(status, rssa_core::model::RunStatus::Failed);
    }
}
