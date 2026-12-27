use anyhow::{Result, anyhow, bail};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use substructure_agent::Secret;
use url::Url;

use crate::Config;

/// The HTTP API of the subs a config is for, called with its `api_key`.
pub struct Api {
    client: Client,
    url: Url,
    key: Option<Secret>,
}

impl Api {
    /// The subs at the config's `public_url`, or on this machine if it has
    /// none. Reads nothing else of the config but its `api_key`, from `env`.
    pub fn of(config: &Config, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let url = match &config.public_url {
            Some(url) => url.clone(),
            None => Url::parse(&format!("http://127.0.0.1:{}", config.port))?,
        };
        Ok(Self {
            client: Client::new(),
            url,
            key: config.api_key(env)?,
        })
    }

    /// A read of `path`, a segment each, with `query`.
    pub fn get(&self, path: &[&str], query: &[(&str, &str)]) -> RequestBuilder {
        let mut url = self.url.clone();
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().extend(path);
        }
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let asked = self.client.get(url);
        match &self.key {
            Some(key) => asked.bearer_auth(&key.0),
            None => asked,
        }
    }
}

/// `answer`, refused with what it says unless it is a success.
pub async fn answered(answer: Response) -> Result<Response> {
    let status = answer.status();
    if status.is_success() {
        return Ok(answer);
    }
    let url = answer.url().clone();
    let said = answer.text().await.unwrap_or_default();
    bail!("subs at {url} answered {status}: {said}")
}

/// `answer`, about `session`.
pub async fn of_session(session: &str, answer: Response) -> Result<Response> {
    if answer.status() == StatusCode::NOT_FOUND {
        return Err(anyhow!("there is no session {session}"));
    }
    answered(answer).await
}
