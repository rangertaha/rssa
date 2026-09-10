//! Feed (source) endpoints — what `rssa feed` calls.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::Json;
use rssa_core::bus::SchedulerCmd;
use rssa_core::model::{Uri, UriId, UriStatus};
use rssa_core::schedule::Schedule;
use rssa_store::repo::UriUpdate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use url::Url;

/// A URI as the API presents it.
#[derive(Debug, Serialize)]
pub struct FeedView {
    pub id: String,
    pub url: String,
    pub domain: String,
    pub parent: Option<String>,
    pub title: Option<String>,
    pub downloaders: Vec<String>,
    pub schedules: Vec<String>,
    pub enabled: bool,
    pub status: UriStatus,
    pub last_run: Option<chrono::DateTime<chrono::Utc>>,
    pub next_run: Option<chrono::DateTime<chrono::Utc>>,
    pub last_error: Option<String>,
    pub failure_count: u32,
    /// When a failing feed will next be tried. `None` unless it is in backoff.
    pub backoff_until: Option<chrono::DateTime<chrono::Utc>>,
    pub object_count: u64,
    /// How to pull fields out of this URI's documents. Usually empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extract_rules: Vec<rssa_core::model::ExtractRule>,
    /// Per-plugin options for this feed, keyed by plugin name.
    ///
    /// Shown because a `PATCH` replaces it whole: without being able to read it
    /// back, a caller could neither see what was stored nor confirm what
    /// landed, and `docs/api.md` walked through exactly that PATCH annotating a
    /// result nothing could observe. Write-only state is state nobody can
    /// safely edit.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub config: std::collections::BTreeMap<String, toml::Value>,
}

impl From<Uri> for FeedView {
    fn from(s: Uri) -> Self {
        // Taken before the struct is picked apart, since it reads two fields.
        let status = s.status();
        FeedView {
            id: s.id.0,
            url: s.url.to_string(),
            domain: s.domain.0,
            parent: s.parent.map(|p| p.0),
            title: s.title,
            downloaders: s.downloaders,
            schedules: s.schedules,
            enabled: s.enabled,
            // What a client should SHOW, not the raw column. Runnability
            // depends on `enabled` and `status`, and nothing writes
            // `UriStatus::Disabled` — so a disabled feed reported `ok` here,
            // `rssa feed list --status disabled` returned an empty list for
            // ever, and `--status ok` returned feeds that will never be
            // fetched. The CLI and TUI apply the same rule, which made this the
            // one renderer of three that still disagreed. `Uri::status()`
            // is now the only way to ask, so a fourth cannot appear.
            status,
            last_run: s.last_run,
            next_run: s.next_run,
            last_error: s.last_error,
            failure_count: s.failure_count,
            backoff_until: s.backoff_until,
            object_count: s.object_count,
            extract_rules: s.extract_rules,
            config: s.config,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    /// A domain record id, or a host — `rssa feed list --domain example.com`.
    pub domain: Option<String>,
    pub status: Option<String>,
    /// Substring match on the URL or title, for the TUI's filter.
    pub q: Option<String>,
}

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<FeedView>>> {
    let sources = match &query.domain {
        // Resolved the same way as `/api/v1/domains/{id}`, because the CLI
        // documents this filter as a HOST and every other identifier in this
        // API takes one. Passing the value straight through as a record id made
        // `--domain example.com` match nothing and report an empty list — which
        // reads as "no feeds here", not "you named the domain a way I don't
        // understand". An unknown host is now a 404, which says the latter.
        Some(d) => {
            let domain = super::domains::resolve(&state, d).await?;
            state.engine.store.uris().list_by_domain(&domain.id).await?
        }
        None => state.engine.store.uris().list().await?,
    };

    let needle = query.q.as_deref().map(str::to_lowercase);

    let views = sources
        .into_iter()
        .filter(|s| {
            query.status.as_deref().is_none_or(|want| {
                // The same rule the response body uses, or `?status=` would
                // filter on one answer and display another.
                status_name(s.status()).eq_ignore_ascii_case(want)
            })
        })
        .filter(|s| {
            needle.as_deref().is_none_or(|n| {
                s.url.as_str().to_lowercase().contains(n)
                    || s.title
                        .as_deref()
                        .is_some_and(|t| t.to_lowercase().contains(n))
            })
        })
        .map(FeedView::from)
        .collect();

    Ok(Json(views))
}

fn status_name(s: UriStatus) -> &'static str {
    match s {
        UriStatus::New => "new",
        UriStatus::Ok => "ok",
        UriStatus::Error => "error",
        UriStatus::Backoff => "backoff",
        UriStatus::Disabled => "disabled",
    }
}

pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<FeedView>> {
    let source = resolve(&state, &id).await?;
    Ok(Json(source.into()))
}

#[derive(Debug, Deserialize)]
pub struct CreateRequest {
    pub url: String,
    #[serde(default)]
    pub schedules: Vec<String>,
    #[serde(default)]
    pub downloaders: Vec<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub config: BTreeMap<String, toml::Value>,
    /// Fetch immediately rather than waiting for the first scheduled run.
    #[serde(default)]
    pub fetch_now: bool,
}

pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateRequest>,
) -> ApiResult<Json<FeedView>> {
    // One producer for "rssa can fetch this", shared with every other creation
    // path — see `FetchableUrl`. The inline copy that used to live here had
    // drifted from the domain-scan handler's.
    let url = rssa_core::model::FetchableUrl::parse(&request.url).map_err(ApiError::from)?;

    // Reject bad cron expressions here, where the user can see the message,
    // rather than letting the scheduler skip them silently later.
    let schedules = if request.schedules.is_empty() {
        state.engine.config.scheduler.default_schedules.clone()
    } else {
        request.schedules
    };
    for expr in &schedules {
        Schedule::parse(expr).map_err(ApiError::from)?;
    }

    let downloaders = if request.downloaders.is_empty() {
        infer_downloaders(&state, url.as_url())
    } else {
        request.downloaders
    };
    for name in &downloaders {
        check_downloader(&state, name)?;
    }

    // The domain is derived inside `Uris::create`, from the feed's own URL
    // and through `DomainKey` — so a feed on `host:8099` lands under the same
    // record as a scan of `http://host:8099/`, and so this handler and the
    // engine's discovery path cannot disagree about which site a feed is on.
    //
    // The parent is resolved, not taken on trust. Every other identifier this
    // endpoint accepts goes through a lookup; this one was written straight
    // into a `record<source>` link, which the schema types but does not check
    // for existence, so `{"parent": "does-not-exist"}` returned 200 with a
    // reference that a GET on the same id then 404s on.
    let parent = match &request.parent {
        Some(id) => {
            // Resolved, but not required to be on the same site: a page
            // legitimately advertises its feed on another host, and discovery
            // creates exactly that link. Requiring same-site here would have
            // made the API stricter than the engine about the same relation.
            Some(resolve(&state, id).await?.id)
        }
        None => None,
    };

    let source = state
        .engine
        .store
        .uris()
        .create(
            &url,
            downloaders,
            schedules,
            parent.as_ref(),
            request.config,
        )
        .await?;

    state
        .engine
        .notify(SchedulerCmd::Upsert(source.id.clone()))
        .await;
    if request.fetch_now {
        state
            .engine
            .notify(SchedulerCmd::FetchNow(source.id.clone()))
            .await;
    }

    // Tell anyone watching that a feed now exists.
    //
    // Updating and deleting both published and creating did not, so a feed
    // added from one terminal took up to thirty seconds to appear in a TUI
    // attached in another — while a delete of the same feed removed the row at
    // once. The engine's own discovery path publishes this; the API was the
    // only creator that was silent, and the TUI has a branch for a feed it has
    // never seen that nothing could reach.
    state
        .engine
        .events
        .publish(rssa_core::bus::Event::UriDiscovered {
            uri: source.id.clone(),
            parent: source.parent.clone(),
            url: source.url.to_string(),
            at: chrono::Utc::now(),
        });

    Ok(Json(source.into()))
}

/// Refuse a downloader this build does not have, or the config has switched off.
///
/// Both, in one place, because they were separate questions with one answer:
/// `has_downloader` was checked and `enabled` was not, so a feed could be
/// created naming a disabled plugin — which then ran anyway, with its options
/// dropped, and charged the failure to the publisher. See
/// [`rssa_core::config::Config::downloader_enabled`].
fn check_downloader(state: &AppState, name: &str) -> ApiResult<()> {
    if !state.engine.registry.has_downloader(name) {
        return Err(ApiError::bad_request(format!(
            "`{name}` is not a registered downloader. Available: {}",
            state
                .engine
                .registry
                .names(rssa_core::plugin::PluginKind::Downloader)
                .join(", ")
        )));
    }
    if !state.engine.config.downloader_enabled(name) {
        return Err(ApiError::bad_request(format!(
            "`{name}` is switched off in the configuration. Set `enabled = true` \
             under `[downloaders.{name}]` to use it."
        )));
    }
    Ok(())
}

/// Pick downloaders for a URL when the user named none, by asking each
/// registered downloader whether it recognises the URL.
fn infer_downloaders(state: &AppState, url: &Url) -> Vec<String> {
    let mut out = Vec::new();
    for name in state
        .engine
        .registry
        .names(rssa_core::plugin::PluginKind::Downloader)
    {
        // A downloader the operator switched off must not be inferred either:
        // this is how a feed came to name `jsonapi` without anyone asking for
        // it.
        if !state.engine.config.downloader_enabled(name) {
            continue;
        }
        let cfg = state.engine.config.downloader_config(name);
        if let Ok(downloader) = state.engine.registry.downloader(name, &cfg) {
            if downloader.accepts(url, None) {
                out.push(name.to_string());
            }
        }
    }
    if out.is_empty() {
        out = state.engine.config.scheduler.default_downloaders.clone();
    }
    out
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateRequest {
    /// Replaces the whole set, matching `feed update <url> -s '@hourly'`.
    pub schedules: Option<Vec<String>>,
    pub downloaders: Option<Vec<String>>,
    pub enabled: Option<bool>,
    /// The feed's own name for it. `null` clears it, which lets the
    /// publisher's title be adopted again; an absent field leaves it alone.
    #[serde(default, deserialize_with = "super::some_option")]
    pub title: Option<Option<String>>,
    pub config: Option<BTreeMap<String, toml::Value>>,
    /// Replaces the whole tree. A merge of two rule trees has no answer a user
    /// could predict, so this sets what you give it.
    pub extract_rules: Option<Vec<rssa_core::model::ExtractRule>>,
}

/// Refuse a rule that cannot work, at the moment it is written.
///
/// A bad selector or an unparseable pattern otherwise fails silently on every
/// poll for ever — the extractor deliberately leaves the feed's own value
/// alone when a rule matches nothing, and "wrong" and "matched nothing" look
/// identical from the outside. The place to tell someone is here.
/// The API's wrapper over the stage's own validator.
///
/// The rules are stored so the `fields` stage can run them; asking that stage's
/// crate whether they are usable is the only way the answer cannot drift from
/// what actually happens at runtime.
fn validate_rules(state: &AppState, rules: &[rssa_core::model::ExtractRule]) -> ApiResult<()> {
    rssa_plugins::stages::fields::validate(rules).map_err(ApiError::bad_request)?;

    // And that every property a rule assigns is one the type declares.
    //
    // The stage cannot ask this: a plugin never links the database, and the
    // catalog is rows. So it is asked here, where the store is, and it is the
    // reason `ExtractRule.field` can safely be a string — a name nothing
    // declares is a `400` naming the alternatives, rather than a rule that
    // stores fine, prints in `rssa feed rules` as though it were in force, and
    // assigns a property no reader will ever look for.
    let catalog = state.engine.store.types();
    check_properties(&catalog, rules, DEFAULT_OBJECT_KIND)
}

/// What a URI's rules build when nothing says otherwise.
///
/// A constant rather than a literal in two places: the day a URI carries its
/// own `object_type`, this is the single default it falls back to.
const DEFAULT_OBJECT_KIND: &str = "article";

fn check_properties(
    catalog: &rssa_core::entity::Catalog,
    rules: &[rssa_core::model::ExtractRule],
    kind: &str,
) -> ApiResult<()> {
    let Some(def) = catalog.get_type(kind) else {
        // The catalog is seeded on first run, so this means somebody deleted
        // the type. Refusing is right: rules for a type that is gone cannot be
        // checked, and storing them unchecked is what this exists to prevent.
        return Err(ApiError::bad_request(format!(
            "there is no `{kind}` type to write rules against"
        )));
    };

    for rule in rules {
        if let Some(property) = &rule.field {
            if def.property(property).is_none() {
                let declared: Vec<&str> = def.properties.iter().map(|p| p.name.as_str()).collect();
                return Err(ApiError::bad_request(format!(
                    "`{kind}` has no property `{property}`. It declares: {}",
                    declared.join(", ")
                )));
            }
        }
        // A declared target is checked the way a mapping would be applied:
        // the relation must hang off this type and point at the kind. A
        // target that cannot be applied would only mislead the classifier.
        if let Some(target) = &rule.target {
            catalog
                .edge(&target.relation, kind, &target.kind, Default::default())
                .map_err(|e| {
                    ApiError::bad_request(format!(
                        "the rule's target `{}` -> `{}` is not something the catalog \
                         allows: {e}",
                        target.relation, target.kind
                    ))
                })?;
        }
        check_properties(catalog, &rule.rules, kind)?;
    }
    Ok(())
}

pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateRequest>,
) -> ApiResult<Json<FeedView>> {
    let existing = resolve(&state, &id).await?;

    if let Some(schedules) = &request.schedules {
        for expr in schedules {
            Schedule::parse(expr).map_err(ApiError::from)?;
        }
    }
    if let Some(downloaders) = &request.downloaders {
        for name in downloaders {
            check_downloader(&state, name)?;
        }
    }

    // Set before the rest, so a request that changes both leaves nothing half
    // applied if the rules are refused.
    if let Some(rules) = &request.extract_rules {
        validate_rules(&state, rules)?;
        state
            .engine
            .store
            .uris()
            .set_extract_rules(&existing.id, rules)
            .await?;
    }

    let updated = state
        .engine
        .store
        .uris()
        .update(
            &existing.id,
            UriUpdate {
                schedules: request.schedules,
                downloaders: request.downloaders,
                enabled: request.enabled,
                title: request.title.clone().flatten(),
                clear_title: matches!(request.title, Some(None)),
                config: request.config,
                parent: None,
            },
        )
        .await?;

    state
        .engine
        .notify(SchedulerCmd::Upsert(updated.id.clone()))
        .await;

    // Tell anyone watching that this feed changed. The TUI has handled this
    // event since it was written and never received one, so a schedule or
    // enabled-state change edited from another client sat stale on screen until
    // the 30-second resync happened to notice.
    state
        .engine
        .events
        .publish(rssa_core::bus::Event::UriUpdated {
            uri: updated.id.clone(),
            at: chrono::Utc::now(),
        });

    Ok(Json(updated.into()))
}

pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let existing = resolve(&state, &id).await?;
    state.engine.store.uris().delete(&existing.id).await?;
    state
        .engine
        .notify(SchedulerCmd::Remove(existing.id.clone()))
        .await;
    state
        .engine
        .events
        .publish(rssa_core::bus::Event::UriRemoved {
            uri: existing.id,
            at: chrono::Utc::now(),
        });
    Ok(Json(serde_json::json!({ "deleted": true })))
}

pub async fn fetch_now(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let existing = resolve(&state, &id).await?;
    state
        .engine
        .notify(SchedulerCmd::FetchNow(existing.id.clone()))
        .await;
    Ok(Json(
        serde_json::json!({ "queued": true, "id": existing.id.0 }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct RunsQuery {
    #[serde(default = "default_run_limit")]
    pub limit: usize,
}

fn default_run_limit() -> usize {
    20
}

pub async fn runs(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<RunsQuery>,
) -> ApiResult<Json<Vec<rssa_core::model::Run>>> {
    let existing = resolve(&state, &id).await?;
    let runs = state
        .engine
        .store
        .runs()
        .recent(Some(&existing.id), query.limit)
        .await?;
    Ok(Json(runs))
}

/// Resolve a path segment that may be a record id *or* a URL.
///
/// The CLI addresses feeds by URL (`rssa feed remove http://example.com/feed`),
/// while the TUI has ids to hand. Accepting both keeps the clients simple.
pub async fn resolve(state: &AppState, id: &str) -> ApiResult<Uri> {
    if let Ok(url) = Url::parse(id) {
        if let Some(source) = state.engine.store.uris().by_url(&url).await? {
            return Ok(source);
        }
    }
    state
        .engine
        .store
        .uris()
        .get(&UriId::new(id))
        .await?
        .ok_or_else(|| ApiError::not_found(format!("feed `{id}`")))
}
