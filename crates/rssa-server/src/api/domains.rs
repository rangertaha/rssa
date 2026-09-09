//! Domain endpoints, including `rssa feed scan`'s discovery.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::Json;
use rssa_core::bus::{Event, SchedulerCmd};
use rssa_core::model::{Domain, DomainId};
use rssa_core::schedule::Schedule;
use rssa_store::repo::DomainKey;
use serde::Deserialize;
use url::Url;

/// `GET /api/v1/domains?tag=&q=&enabled=&limit=&offset=`
#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    /// A tag every returned domain must carry — `no-feed`, `country:gbr`.
    pub tag: Option<String>,
    /// A substring of the host.
    pub q: Option<String>,
    pub enabled: Option<bool>,
    /// Zero, or absent, means every match.
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<Domain>>> {
    // Narrowed on the server, because a shipped installation knows about
    // sixteen thousand sites and the alternative is sending all of them on
    // every `rssa domain list` so the client can throw most away.
    let filter = rssa_store::repo::DomainFilter {
        tag: query.tag,
        query: query.q,
        enabled: query.enabled,
        limit: query.limit,
        offset: query.offset,
    };
    Ok(Json(
        state.engine.store.domains().list_filtered(&filter).await?,
    ))
}

pub async fn get(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Domain>> {
    Ok(Json(resolve(&state, &id).await?))
}

#[derive(Debug, Deserialize)]
pub struct CreateRequest {
    /// A bare host or any URL on it.
    pub host: String,
}

pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateRequest>,
) -> ApiResult<Json<Domain>> {
    let key = normalize_host(&request.host)?;
    Ok(Json(state.engine.store.domains().ensure(&key).await?))
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateRequest {
    pub enabled: Option<bool>,
    /// The language this site publishes in, as a BCP-47 tag: `en`, `fr`,
    /// `pt-BR`. `null` clears it back to unknown, which is deliberately not the
    /// same as English.
    #[serde(default, deserialize_with = "super::some_option")]
    pub lang: Option<Option<String>>,
}

pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateRequest>,
) -> ApiResult<Json<Domain>> {
    let mut domain = resolve(&state, &id).await?;

    // Disabling a domain disables everything under it, which is the only thing
    // a user could mean by it — but the instruction is also recorded on the
    // domain itself. It is an answer about the *site*, and the feeds beneath a
    // site come and go; keeping it only on the children would mean the flag the
    // caller just set could not be read back, which is exactly what used to
    // happen: this handler acted on the children and then returned the
    // untouched record, so the response said `enabled: true` immediately after
    // the caller set it to false.
    // A site-wide switch, and only that.
    //
    // It writes the flag to every feed beneath the domain, so enabling a site
    // enables all of them — including any the operator had disabled
    // individually. Nothing records WHY a feed is off, so the switch cannot
    // distinguish "the site turned this off" from "the operator did", and
    // enable therefore clobbers the second. Making it reversible means either a
    // per-URI record of who disabled it (a migration and a model field) or
    // masking `enabled` behind the domain's flag on read, the way
    // `Uri::status()` masks the stored status. Both are real designs; this
    // is neither, and `docs/api.md` says so rather than pretending otherwise.
    // A site's language is a fact about the site, and knowing it before
    // anything has been fetched is what makes "news in French" a filter rather
    // than a full-text guess. Applied before `enabled`, so a request carrying
    // both returns a record with both already on it.
    if let Some(lang) = request.lang {
        domain = state
            .engine
            .store
            .domains()
            .set_language(&domain.id, lang.as_deref())
            .await?;
    }

    if let Some(enabled) = request.enabled {
        domain = state
            .engine
            .store
            .domains()
            .set_enabled(&domain.id, enabled)
            .await?;

        for source in state.engine.store.uris().list_by_domain(&domain.id).await? {
            state
                .engine
                .store
                .uris()
                .update(
                    &source.id,
                    rssa_store::repo::UriUpdate {
                        clear_title: false,
                        enabled: Some(enabled),
                        ..Default::default()
                    },
                )
                .await?;
            state
                .engine
                .notify(SchedulerCmd::Upsert(source.id.clone()))
                .await;
            // The feed handler publishes this when it changes one feed; the
            // site-wide switch changes many and used to publish nothing, so an
            // attached TUI went on showing every feed under a disabled domain
            // as enabled and healthy until the 30-second resync.
            state.engine.events.publish(Event::UriUpdated {
                uri: source.id,
                at: chrono::Utc::now(),
            });
        }
    }

    Ok(Json(domain))
}

pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let domain = resolve(&state, &id).await?;

    // One transaction for the whole site. A loop of individual deletes could
    // fail on the eleventh feed of twenty, having already destroyed the first
    // ten and everything they ever produced, and return an error that reads
    // like nothing happened.
    //
    // The ids come back FROM the transaction rather than from a list read
    // beforehand: a feed created under this domain in between — by another
    // client, or by discovery — is deleted by the cascade, and a stale snapshot
    // would leave the scheduler firing at a row that no longer exists and the
    // TUI showing it.
    let removed = state
        .engine
        .store
        .domains()
        .delete_cascade(&domain.id)
        .await?;

    // Only after the database has committed. Telling the scheduler and the
    // clients about a delete that then failed would be worse than telling them
    // late.
    for source in &removed {
        state
            .engine
            .notify(SchedulerCmd::Remove(source.clone()))
            .await;
        // The TUI drops a row on this event and on nothing else; without it a
        // deleted feed stays on screen as live until the 30-second resync, and
        // acting on that row returns 404.
        state.engine.events.publish(Event::UriRemoved {
            uri: source.clone(),
            at: chrono::Utc::now(),
        });
    }
    let sources = removed;

    Ok(Json(
        serde_json::json!({ "deleted": true, "sources": sources.len() }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct ScanRequest {
    /// The page to scan. Defaults to `https://<host>/`.
    pub url: Option<String>,
    #[serde(default)]
    pub schedules: Vec<String>,
}

/// `rssa feed scan <domain>`: create the domain, register the page itself as a
/// source using the HTML downloader — which reports the feeds it advertises —
/// and let discovery extend the `DOMAIN -> URI -> URI` chain from there.
pub async fn scan(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<ScanRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    // Refused BEFORE anything is written.
    //
    // Scanning is the `html` downloader by definition, so an operator who
    // switched it off has switched scanning off — and this path hard-codes the
    // name, so it walked straight past the check the feed endpoints apply.
    //
    // The check also has to come first: it used to sit below `Domains::ensure`,
    // which is a real insert, so a scan the caller was told did not happen
    // still left a domain record behind — listed by `rssa domain list`, with no
    // feeds under it and nothing to tell it from a site that had gone quiet.
    let scraper = rssa_plugins::downloaders::html::NAME;
    if !state.engine.config.downloader_enabled(scraper) {
        return Err(ApiError::bad_request(format!(
            "scanning uses the `{scraper}` downloader, which is switched off in \
             the configuration. Set `enabled = true` under `[downloaders.{scraper}]`."
        )));
    }

    // Work out both the page to scan and the domain it belongs to.
    //
    // When the caller gave a full URL — `rssa feed scan http://example.com:8080/`
    // — that URL *is* the page to scan. Rebuilding it from the bare host would
    // silently drop the port and force https, fetching something else entirely.
    // Work out both the page to scan and the domain it belongs to.
    //
    // When the caller gave a full URL — `rssa feed scan http://example.com:8080/`
    // — that URL *is* the page to scan. Rebuilding it from the bare host would
    // silently drop the port and force https, fetching a different origin.
    //
    // And when we already HAVE the domain record, we use it rather than
    // re-deriving a key from a rebuilt URL. That round-trip is not lossless: a
    // host stored as `example.com:443` rebuilds to `https://example.com:443/`,
    // whose port is None because 443 is https's default, so the key came back
    // as `example.com` and `ensure` created a SECOND record for one origin —
    // the exact defect DomainKey exists to prevent.
    // The page to scan is what the caller named. The domain record, when we
    // have one, settles only the KEY.
    //
    // Those are two different questions and answering both from the record was
    // a regression: `rssa feed scan https://example.com/blog/` on a site
    // already tracked threw the URL away and rebuilt `https://example.com/`, so
    // it scanned the front page and reported the root as already tracked —
    // `/blog/` never looked at. Worse for `http://127.0.0.1:8080/`, which came
    // back as `https://…` and could not be fetched at all. The handler's own
    // comment above says exactly this and the code stopped doing it.
    //
    // Rebuilding from the host is still right when the caller gave nothing but
    // a host, and the record is still authoritative for the key: `example.com:443`
    // rebuilt to a URL and re-derived would come back as `example.com` and
    // `ensure` would create a second record for one origin.
    // Resolved FIRST, because the fallback below needs to know HOW it resolved.
    let found = find_how(&state, &id).await?;
    let resolved_by_id = found.as_ref().is_some_and(|(_, by_id)| *by_id);
    let existing = found.map(|(domain, _)| domain);

    let url = match &request.url {
        // Through `scan_url`, like the bare-host branch: parsing it directly
        // skipped the http(s) check, so `{"url": "ftp://…"}` was answered 200
        // and created a source the transport can never fetch.
        Some(explicit) => scan_url(explicit)?,

        // No URL in the body, so the page comes from `{id}` — see
        // `page_to_scan`, which owns that rule and is tested on all three
        // things that segment can be.
        None => scan_url(page_to_scan(
            &id,
            resolved_by_id.then(|| existing.as_ref().expect("resolved by id").host.as_str()),
        ))?,
    };

    let schedules = if request.schedules.is_empty() {
        state.engine.config.scheduler.default_schedules.clone()
    } else {
        request.schedules
    };
    for expr in &schedules {
        Schedule::parse(expr).map_err(ApiError::from)?;
    }

    // Fetched BEFORE ANYTHING IS WRITTEN — above `Domains::ensure`, which is a
    // real insert.
    //
    // Two failures, and the second is the one this handler's own comment
    // already warned about:
    //
    // The URI. Creating it and queuing a fetch meant a page the site forbids in
    // `robots.txt`, or one that is simply not there, became a source that fails
    // on every poll for ever, climbing the backoff curve. Across the 15,428
    // sites the shipped seed carries with no feed, a bulk scan would leave
    // thousands of them — rssa politely asking servers that had said no.
    //
    // The DOMAIN. Checking below `ensure` leaves a domain record behind for a
    // scan the caller was told did not happen: listed by `rssa domain list`,
    // with no feeds under it, and nothing to tell it from a site that has gone
    // quiet. That is why the downloader-enabled check above sits where it does,
    // and this belongs beside it.
    //
    // Through the engine's own client, so this gets the same policy a
    // downloader does: robots on every hop, no blind redirects, the body cap,
    // the per-host limit. A second client to ask would be a second policy stack.
    if let Err(e) = state
        .engine
        .http
        .get(url.as_url(), rssa_core::plugin::HttpRequest::default())
        .await
    {
        return Err(ApiError::bad_request(format!(
            "{url} cannot be fetched, so tracking it would create a source that \
             fails on every poll: {e}"
        )));
    }

    let domain = match existing {
        Some(domain) => domain,
        None => {
            let key = DomainKey::of(url.as_url())?;
            state.engine.store.domains().ensure(&key).await?
        }
    };

    // Already tracked: just run it again rather than failing.
    if let Some(existing) = state.engine.store.uris().by_url(url.as_url()).await? {
        state
            .engine
            .notify(SchedulerCmd::FetchNow(existing.id.clone()))
            .await;
        return Ok(Json(serde_json::json!({
            "domain": domain.id.0,
            "source": existing.id.0,
            "created": false,
            "scanning": true
        })));
    }

    let source = state
        .engine
        .store
        .uris()
        .create(
            &url,
            vec![scraper.to_string()],
            schedules,
            None,
            Default::default(),
        )
        .await?;

    state
        .engine
        .notify(SchedulerCmd::Upsert(source.id.clone()))
        .await;
    state
        .engine
        .notify(SchedulerCmd::FetchNow(source.id.clone()))
        .await;

    // Same reason as `feeds::create`: a client watching the event stream must
    // learn about a new feed now, not at its next 30-second resync.
    state
        .engine
        .events
        .publish(rssa_core::bus::Event::UriDiscovered {
            uri: source.id.clone(),
            parent: None,
            url: source.url.to_string(),
            at: chrono::Utc::now(),
        });

    Ok(Json(serde_json::json!({
        "domain": domain.id.0,
        "source": source.id.0,
        "created": true,
        "scanning": true
    })))
}

/// Which string names the page to scan.
///
/// `{id}` accepts THREE things — a record id, a host, or any URL on the site —
/// and the right answer differs for one of them. This function exists because
/// getting it wrong has now happened twice, in opposite directions:
///
/// - **A host or a URL IS the page**, and must be used verbatim. Rebuilding it
///   from the stored record loses the path, so
///   `rssa feed scan https://example.com/blog/` scans the front page and
///   reports it as already tracked with `/blog/` never looked at; and it loses
///   the scheme and port, so a re-scan of `http://127.0.0.1:8080/` comes back
///   as `https://…` and cannot be fetched at all. Worse, both only happen on
///   the SECOND run, because the first has no record to rebuild from.
/// - **A record id is not a page.** Ids are database-generated, so building a
///   URL from one gives `https://<random token>/`, DNS fails, and the caller is
///   told their site "cannot be fetched, so tracking it would create a source
///   that fails on every poll" — about a site that is up and tracked. Only the
///   shipped client escaped that, by always passing a host.
///
/// So the record's host is used only when the segment WAS a record id, which
/// the caller establishes by looking it up as one.
fn page_to_scan<'a>(segment: &'a str, host_if_resolved_by_id: Option<&'a str>) -> &'a str {
    host_if_resolved_by_id.unwrap_or(segment)
}

/// The page to scan, from either a full URL or a bare host.
///
/// A bare host gets `https://` and a root path; a full URL is used as given, so
/// its scheme, port and path all survive.
fn scan_url(input: &str) -> ApiResult<rssa_core::model::FetchableUrl> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("a domain needs a host"));
    }

    // A string that already parses as a URL is taken as one. A non-http scheme
    // is refused outright rather than being re-parsed as a host, which would
    // turn `ftp://example.com` into the nonsense host `ftp`.
    if let Ok(url) = Url::parse(trimmed) {
        if url.host_str().is_some() {
            // `FetchableUrl` owns the http(s) rule for every creation path;
            // this function's own job is only the bare-host convenience.
            return rssa_core::model::FetchableUrl::of(&url)
                .map_err(|e| ApiError::bad_request(format!("`{input}`: {e}")));
        }
    }

    rssa_core::model::FetchableUrl::parse(&format!("https://{trimmed}"))
        .map_err(|_| ApiError::bad_request(format!("`{input}` is not a host or URL")))
}

/// Accept `example.com`, `https://example.com/anything`, or `example.com:8080`.
///
/// The rule for what a host *is* belongs to [`DomainKey`], which every other
/// call site shares; all this adds is the CLI's convenience of writing a bare
/// host where a URL is meant.
fn normalize_host(input: &str) -> ApiResult<DomainKey> {
    Ok(DomainKey::of(scan_url(input)?.as_url())?)
}

/// Resolve a path segment that may be a record id *or* a host.
///
/// Shared with the feeds endpoint's `?domain=` filter, so that a host means the
/// same thing wherever a domain is named.
/// The domain a path segment names, if it is there.
///
/// **By id OR by host**, which is what every caller actually sends: record ids
/// are generated by the database, so `rssa feed scan example.com` — and the
/// documented `{id}` — can only ever match by host. `scan` used to look up by
/// id alone, so its "we already have this domain" branch was dead for every
/// shipped client and it fell through to rebuilding a URL from the host and
/// deriving the key again. That round trip is not lossless: a domain stored as
/// `example.com:443` rebuilds to `https://example.com:443/`, whose port the URL
/// crate drops as https's default, so the key came back `example.com` and a
/// SECOND record was created for one origin — the exact split `DomainKey`
/// exists to prevent.
pub(super) async fn find(state: &AppState, id: &str) -> ApiResult<Option<Domain>> {
    Ok(find_how(state, id).await?.map(|(domain, _)| domain))
}

/// How `{id}` matched, alongside what it matched.
///
/// `true` means the segment was a RECORD ID rather than a host or a URL. Only
/// `scan` needs to know, and it needs to badly — see [`page_to_scan`] — but it
/// must not ask by repeating the id lookup itself: two resolvers over one
/// segment is the shape that drifts, and this one already tries the id first.
pub(super) async fn find_how(state: &AppState, id: &str) -> ApiResult<Option<(Domain, bool)>> {
    if let Some(domain) = state.engine.store.domains().get(&DomainId::new(id)).await? {
        return Ok(Some((domain, true)));
    }
    // A malformed host is a bad request, not a missing site. Swallowing the
    // error here turned `GET /api/v1/domains/ftp://example.com/pub` from a 400
    // saying what is wrong with the string into a 404 saying there is no such
    // site — which there could not be, because that is not a site name.
    let key = normalize_host(id)?;
    Ok(state
        .engine
        .store
        .domains()
        .by_host(&key)
        .await?
        .map(|domain| (domain, false)))
}

pub(super) async fn resolve(state: &AppState, id: &str) -> ApiResult<Domain> {
    find(state, id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("domain `{id}`")))
}

#[cfg(test)]
mod tests {
    use super::{page_to_scan, scan_url};

    #[test]
    fn a_url_or_host_in_the_path_segment_is_scanned_as_given() {
        // `find_how` reports `false` for these — they matched by HOST, not by
        // id — so the second argument is `None` and the segment stands.
        //
        // This is the regression this has had twice, in the direction that
        // loses the caller's page. It only bites on the SECOND run, because the
        // first has no record to rebuild from, so it presents as "scanning
        // worked once and then started scanning the wrong page".
        assert_eq!(
            page_to_scan("https://example.com/blog/", None),
            "https://example.com/blog/",
            "the path the caller named must survive the site being tracked"
        );
        assert_eq!(
            page_to_scan("http://127.0.0.1:8080/", None),
            "http://127.0.0.1:8080/",
            "so must the scheme and the port — rebuilt from a bare host this \
             becomes https:// and cannot be fetched at all"
        );
        assert_eq!(page_to_scan("example.com", None), "example.com");
    }

    #[test]
    fn a_record_id_is_replaced_by_the_host_it_names() {
        // The other direction, and the one that made this a function. A domain
        // id taken straight out of `GET /api/v1/domains` is a generated token,
        // so scanning it built `https://<token>/` and 400'd about a site that
        // was up and tracked.
        assert_eq!(
            page_to_scan("k3jf9xq2m1", Some("example.com")),
            "example.com"
        );
    }

    #[test]
    fn the_three_cases_produce_the_urls_the_docs_promise() {
        // End to end through `scan_url`, since that is what the handler does
        // with the answer.
        let url = |s: &str, host: Option<&str>| {
            scan_url(page_to_scan(s, host))
                .expect("a scannable page")
                .to_string()
        };
        assert_eq!(
            url("https://example.com/blog/", None),
            "https://example.com/blog/"
        );
        assert_eq!(url("example.com", None), "https://example.com/");
        assert_eq!(
            url("k3jf9xq2m1", Some("example.com")),
            "https://example.com/"
        );
    }
}
