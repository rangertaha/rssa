//! A model-backed embedder: text to vector over an OpenAI-compatible
//! `/v1/embeddings` endpoint.
//!
//! The built-in hasher (`rssa_core::vector::HashEmbedder`) understands
//! spelling; a model understands meaning. This is how one plugs in — Ollama,
//! a hosted provider, anything serving the same request shape — chosen by
//! `[classifier.embedder] kind = "http"`.
//!
//! # This is not a crawl fetch
//!
//! It does not go through the policed HTTP stack the downloaders use: there
//! is no robots.txt to honour on an embedding API, no redirect to follow, no
//! body cap to apply, and the request is a `POST` with a JSON body, which
//! that stack does not do. It is a plain client with a short timeout and no
//! redirects, and it talks to exactly one configured URL.
//!
//! # It runs on the crawl's path
//!
//! Every value the store exporter classifies asks for a vector, so a slow
//! endpoint slows the crawl. The timeout is short for that reason, and on a
//! failure the object is stored without a vector and the value skipped,
//! never held: `rssa classifier reindex` picks them up later.

use async_trait::async_trait;
use rssa_core::config::{ClassifierConfig, EmbedderConfig};
use rssa_core::vector::{self, Embedder, HashEmbedder, DIMENSION};
use rssa_core::{Error, Result};
use std::sync::Arc;

pub struct HttpEmbedder {
    client: reqwest::Client,
    url: String,
    model: Option<String>,
    token: Option<String>,
    space: String,
    dimensions: bool,
}

impl HttpEmbedder {
    pub fn new(cfg: &EmbedderConfig) -> Result<Self> {
        let url = cfg.url.clone().ok_or_else(|| {
            Error::config("classifier.embedder.url is required for kind = \"http\"")
        })?;
        // The token is read by NAME. The value never sits in a config file.
        let token = match &cfg.api_key_env {
            Some(name) => Some(std::env::var(name).map_err(|_| {
                Error::config(format!(
                    "classifier.embedder.api_key_env names `{name}`, which is not set"
                ))
            })?),
            None => None,
        };
        let client = reqwest::Client::builder()
            .timeout(cfg.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::config(format!("building the embedding client: {e}")))?;
        let space = format!(
            "http:{}:{DIMENSION}",
            cfg.model.as_deref().unwrap_or("default")
        );
        Ok(Self {
            client,
            url,
            model: cfg.model.clone(),
            token,
            space,
            dimensions: cfg.dimensions,
        })
    }
}

#[derive(serde::Serialize)]
struct Request<'a> {
    input: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    /// Asked for when configured, and honoured by models that support
    /// truncation. Left out for a model that rejects the parameter; it then
    /// returns its native width and [`vector::fit`] makes it fit.
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

#[derive(serde::Deserialize)]
struct Response {
    data: Vec<Embedding>,
}

#[derive(serde::Deserialize)]
struct Embedding {
    index: usize,
    embedding: Vec<f32>,
}

#[async_trait]
impl Embedder for HttpEmbedder {
    fn space(&self) -> &str {
        &self.space
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut req = self.client.post(&self.url).json(&Request {
            input: texts,
            model: self.model.as_deref(),
            dimensions: self.dimensions.then_some(DIMENSION),
        });
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        let response = req.send().await.map_err(|e| {
            Error::transient("embedder", anyhow::anyhow!("embedding request failed: {e}"))
        })?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(Error::transient(
                "embedder",
                anyhow::anyhow!(
                    "embedding endpoint answered {status}: {}",
                    body.chars().take(200).collect::<String>()
                ),
            ));
        }
        let parsed: Response = response.json().await.map_err(|e| {
            Error::transient(
                "embedder",
                anyhow::anyhow!("embedding response was not JSON: {e}"),
            )
        })?;
        if parsed.data.len() != texts.len() {
            return Err(Error::transient(
                "embedder",
                anyhow::anyhow!(
                    "asked for {} embeddings and got {}",
                    texts.len(),
                    parsed.data.len()
                ),
            ));
        }
        let mut out = vec![Vec::new(); texts.len()];
        for e in parsed.data {
            if e.index < out.len() {
                out[e.index] = vector::fit(e.embedding);
            }
        }
        Ok(out)
    }
}

/// The embedder the configuration asks for.
pub fn embedder(cfg: &ClassifierConfig) -> Result<Arc<dyn Embedder>> {
    match cfg.embedder.kind.as_str() {
        "http" => Ok(Arc::new(HttpEmbedder::new(&cfg.embedder)?)),
        _ => Ok(Arc::new(HashEmbedder)),
    }
}
