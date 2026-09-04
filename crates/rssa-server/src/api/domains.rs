//! Domain endpoints, including `rssa feed scan`'s discovery.

use super::{ApiError, ApiResult, AppState};
use axum::extract::{Path, State};
use axum::Json;
use rssa_core::bus::SchedulerCmd;
use rssa_core::model::{Domain, DomainId};
use rssa_core::schedule::Schedule;
use serde::Deserialize;
use url::Url;

pub async fn list(State(state): State<AppState>) -> ApiResult<Json<Vec<Domain>>> {
    Ok(Json(state.engine.store.domains().list().await?))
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
    let host = normalize_host(&request.host)?;
    Ok(Json(state.engine.store.domains().ensure(&host).await?))
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateRequest {
    pub enabled: Option<bool>,
}

pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateRequest>,
) -> ApiResult<Json<Domain>> {
    let domain = resolve(&state, &id).await?;

    // Disabling a domain disables everything under it, which is the only thing
    // a user could mean by it.
    if let Some(enabled) = request.enabled {
        for source in state
            .engine
            .store
            .sources()
            .list_by_domain(&domain.id)
            .await?
        {
            state
                .engine
                .store
                .sources()
                .update(
                    &source.id,
                    rssa_store::repo::SourceUpdate {
                        enabled: Some(enabled),
                        ..Default::default()
                    },
                )
                .await?;
            state.engine.notify(SchedulerCmd::Upsert(source.id)).await;
        }
    }

    Ok(Json(domain))
}

pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let domain = resolve(&state, &id).await?;

    let sources = state
        .engine
        .store
        .sources()
        .list_by_domain(&domain.id)
        .await?;
    for source in &sources {
        state.engine.store.sources().delete(&source.id).await?;
        state
            .engine
            .notify(SchedulerCmd::Remove(source.id.clone()))
            .await;
    }
    state.engine.store.domains().delete(&domain.id).await?;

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
    // Work out both the page to scan and the domain it belongs to.
    //
    // When the caller gave a full URL — `rssa feed scan http://example.com:8080/`
    // — that URL *is* the page to scan. Rebuilding it from the bare host would
    // silently drop the port and force https, fetching something else entirely.
    let (url, host) = if let Some(explicit) = &request.url {
        let url = Url::parse(explicit)
            .map_err(|e| ApiError::bad_request(format!("`{explicit}`: {e}")))?;
        let host = host_of(&url)?;
        (url, host)
    } else if let Some(domain) = state
        .engine
        .store
        .domains()
        .get(&DomainId::new(&id))
        .await?
    {
        let url = Url::parse(&format!("https://{}/", domain.host))
            .map_err(|e| ApiError::bad_request(format!("`{}`: {e}", domain.host)))?;
        (url, domain.host)
    } else {
        let url = scan_url(&id)?;
        let host = host_of(&url)?;
        (url, host)
    };

    let schedules = if request.schedules.is_empty() {
        state.engine.config.scheduler.default_schedules.clone()
    } else {
        request.schedules
    };
    for expr in &schedules {
        Schedule::parse(expr).map_err(ApiError::from)?;
    }

    let domain = state.engine.store.domains().ensure(&host).await?;

    // Already tracked: just run it again rather than failing.
    if let Some(existing) = state.engine.store.sources().by_url(&url).await? {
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
        .sources()
        .create(
            &domain,
            &url,
            vec![rssa_plugins::downloaders::html::NAME.to_string()],
            schedules,
            None,
            Default::default(),
        )
        .await?;

    state
        .engine
        .register_domain(source.id.clone(), domain.clone())
        .await;
    state
        .engine
        .notify(SchedulerCmd::Upsert(source.id.clone()))
        .await;
    state
        .engine
        .notify(SchedulerCmd::FetchNow(source.id.clone()))
        .await;

    Ok(Json(serde_json::json!({
        "domain": domain.id.0,
        "source": source.id.0,
        "created": true,
        "scanning": true
    })))
}

/// The page to scan, from either a full URL or a bare host.
///
/// A bare host gets `https://` and a root path; a full URL is used as given, so
/// its scheme, port and path all survive.
fn scan_url(input: &str) -> ApiResult<Url> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("a domain needs a host"));
    }

    // A string that already parses as a URL is taken as one. A non-http scheme
    // is refused outright rather than being re-parsed as a host, which would
    // turn `ftp://example.com` into the nonsense host `ftp`.
    if let Ok(url) = Url::parse(trimmed) {
        if url.host_str().is_some() {
            return match url.scheme() {
                "http" | "https" => Ok(url),
                other => Err(ApiError::bad_request(format!(
                    "`{input}`: rssa can only scan http(s) URLs, not `{other}`"
                ))),
            };
        }
    }

    Url::parse(&format!("https://{trimmed}"))
        .ok()
        .filter(|u| u.host_str().is_some())
        .ok_or_else(|| ApiError::bad_request(format!("`{input}` is not a host or URL")))
}

/// The domain key for a URL: its host, plus the port when one is given.
///
/// The port is part of the key because `example.com:8080` and `example.com` are
/// different origins serving different things.
fn host_of(url: &Url) -> ApiResult<String> {
    let host = url
        .host_str()
        .ok_or_else(|| ApiError::bad_request(format!("`{url}` has no host")))?
        .to_ascii_lowercase();

    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// Accept `example.com`, `https://example.com/anything`, or `example.com:8080`.
fn normalize_host(input: &str) -> ApiResult<String> {
    host_of(&scan_url(input)?)
}

async fn resolve(state: &AppState, id: &str) -> ApiResult<Domain> {
    if let Some(domain) = state.engine.store.domains().get(&DomainId::new(id)).await? {
        return Ok(domain);
    }
    let host = normalize_host(id)?;
    state
        .engine
        .store
        .domains()
        .by_host(&host)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("domain `{id}`")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_accepted_bare_or_as_a_url() {
        assert_eq!(normalize_host("example.com").unwrap(), "example.com");
        assert_eq!(
            normalize_host("https://example.com/feed").unwrap(),
            "example.com"
        );
        assert_eq!(normalize_host("HTTP://Example.COM").unwrap(), "example.com");
        assert_eq!(normalize_host("  example.com  ").unwrap(), "example.com");
        assert!(normalize_host("").is_err());
    }

    #[test]
    fn a_port_is_part_of_the_domain_key() {
        // example.com:8080 and example.com are different origins.
        assert_eq!(
            normalize_host("http://example.com:8080/").unwrap(),
            "example.com:8080"
        );
        assert_eq!(
            normalize_host("example.com:8080").unwrap(),
            "example.com:8080"
        );
        assert_ne!(
            normalize_host("http://example.com:8080/").unwrap(),
            normalize_host("http://example.com/").unwrap()
        );
    }

    #[test]
    fn scanning_a_full_url_keeps_its_scheme_port_and_path() {
        // `rssa feed scan http://example.com:8099/news` must fetch exactly that,
        // not a reconstructed https://example.com/.
        let url = scan_url("http://example.com:8099/news").unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.port(), Some(8099));
        assert_eq!(url.path(), "/news");
        assert_eq!(url.as_str(), "http://example.com:8099/news");
    }

    #[test]
    fn scanning_a_bare_host_assumes_https_and_the_root() {
        let url = scan_url("example.com").unwrap();
        assert_eq!(url.as_str(), "https://example.com/");
    }

    #[test]
    fn a_non_http_url_is_refused_rather_than_reinterpreted() {
        let err = scan_url("ftp://example.com/").unwrap_err();
        assert!(err.error.contains("ftp"), "{}", err.error);
        assert!(scan_url("").is_err());
    }
}
