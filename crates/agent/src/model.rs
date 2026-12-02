use std::sync::Arc;
use std::time::Duration;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};
use tokio::time::timeout;

use crate::error::say;
use crate::{
    Catalog, Contents, Error, Llm, Message, ModelCall, Parser, Part, Profiles, Provider, Reply,
    Settings, render,
};

/// Runs model calls.
pub const MODEL: &str = "model";

/// Anthropic's API version.
pub const VERSION: &str = "2023-06-01";

/// Runs `model` calls on the model blocks they name, as the catalog has
/// them, with their settings and the files on their paths from the blobs.
/// A request larger than its model takes is refused unsent. OpenAI's API
/// also serves OpenRouter.
pub struct ModelExecutor {
    http: reqwest::Client,
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    profiles: Arc<Profiles>,
}

/// Why a try failed, and how long to wait before the next, if one could
/// succeed.
struct Failed {
    reason: String,
    retry: Option<Duration>,
}

impl ModelExecutor {
    pub fn new(catalog: Arc<dyn Catalog>, blobs: Arc<dyn Blobs>, profiles: Arc<Profiles>) -> Self {
        Self {
            http: reqwest::Client::new(),
            catalog,
            blobs,
            profiles,
        }
    }

    /// Sends the call's request until it is answered, or fails for good.
    async fn call(&self, run: &Run) -> Result<Reply, String> {
        let call: ModelCall = serde_json::from_value(run.body.clone()).map_err(say)?;
        let llm = self.catalog.llm(&call.llm).await.map_err(say)?;
        let llm = llm.ok_or_else(|| format!("no llm is named {}", call.llm))?;
        let settings = self.blobs.get(&call.settings).await.map_err(say)?;
        let settings =
            settings.ok_or_else(|| format!("settings {} are not stored", call.settings))?;
        let settings: Settings = serde_json::from_slice(&settings).map_err(say)?;
        let path = path(run)?;
        let contents = self.contents(&path).await?;
        let body = render(&path, &call, &settings, llm.provider, &contents);
        let body = body.map_err(say)?;
        let profile = self.profiles.profile(&call.llm, &call.model).await?;
        if let Some(max) = profile.max_request
            && body.len() as u64 > max
        {
            let size = body.len();
            let model = call.model;
            return Err(format!(
                "the request is {size} bytes, and {model} takes at most {max}"
            ));
        }
        let mut tried = 0;
        loop {
            tried += 1;
            let doubled = 2u32.saturating_pow(tried - 1);
            let backoff = Duration::from_millis(500).saturating_mul(doubled);
            let backoff = backoff.min(llm.max_retry_wait);
            match self.try_once(run, &llm, &body, backoff).await {
                Ok(reply) => return Ok(reply),
                Err(Failed {
                    retry: Some(wait), ..
                }) if tried <= llm.retries => tokio::time::sleep(wait).await,
                Err(failed) => return Err(failed.reason),
            }
        }
    }

    /// The bytes of the blobs on `path`, by hash.
    async fn contents(&self, path: &[Message]) -> Result<Contents, String> {
        let mut contents = Contents::new();
        let parts = path.iter().flat_map(|message| &message.content);
        let hashes = parts.filter_map(|part| match part {
            Part::Blob { hash, .. } => Some(hash),
            Part::Text { blob, .. } => blob.as_ref(),
            _ => None,
        });
        for hash in hashes {
            if !contents.contains_key(hash) {
                let found = self.blobs.get(hash).await.map_err(say)?;
                let bytes = found.ok_or_else(|| say(Error::Unstored(hash.clone())))?;
                contents.insert(hash.clone(), bytes);
            }
        }
        Ok(contents)
    }

    async fn try_once(
        &self,
        run: &Run,
        llm: &Llm,
        body: &[u8],
        backoff: Duration,
    ) -> Result<Reply, Failed> {
        let response = self.send(llm, body, backoff).await?;
        let status = response.status();
        if !status.is_success() {
            let busy = status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error();
            let wait = retry_after(&response).unwrap_or(backoff);
            let wait = wait.min(llm.max_retry_wait);
            return Err(Failed {
                reason: failure(response).await,
                retry: busy.then_some(wait),
            });
        }

        let failed = |error: Error| Failed {
            retry: matches!(error, Error::Overloaded(_) | Error::Unfinished).then_some(backoff),
            reason: say(error),
        };
        let mut parser = Parser::new(llm.provider);
        let mut line = |line: &[u8]| {
            let line = String::from_utf8_lossy(line);
            for delta in parser
                .line(line.trim_end_matches(['\r', '\n']))
                .map_err(failed)?
            {
                let delta = serde_json::to_value(delta).expect("plain data");
                run.host.progress(&run.session, &run.call.id, delta);
            }
            Ok(())
        };
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        while let Some(chunk) = timeout(llm.stream_timeout, stream.next())
            .await
            .map_err(|_| silent(llm, backoff))?
        {
            let chunk = chunk.map_err(|error| Failed {
                reason: say(error.without_url()),
                retry: Some(backoff),
            })?;
            buffer.extend_from_slice(&chunk);
            while let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                let rest = buffer.split_off(end + 1);
                line(&buffer)?;
                buffer = rest;
            }
        }
        line(&buffer)?;
        parser.finish().map_err(failed)
    }

    async fn send(&self, llm: &Llm, body: &[u8], backoff: Duration) -> Result<Response, Failed> {
        let path = match llm.provider {
            Provider::Anthropic => "/messages",
            Provider::Openai => "/chat/completions",
        };
        let url = format!("{}{path}", llm.url());
        let request = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .body(body.to_vec());
        let request = match llm.provider {
            Provider::Anthropic => request
                .header("x-api-key", &llm.key)
                .header("anthropic-version", VERSION),
            Provider::Openai => request.bearer_auth(&llm.key),
        };
        let sent = timeout(llm.stream_timeout, request.send()).await;
        sent.map_err(|_| silent(llm, backoff))?
            .map_err(|error| Failed {
                retry: (!error.is_builder()).then_some(backoff),
                reason: say(error.without_url()),
            })
    }
}

#[async_trait]
impl Executor for ModelExecutor {
    async fn run(&self, run: Run) -> Command {
        let close = match self.call(&run).await {
            Ok(Reply {
                message,
                stop,
                usage,
            }) => {
                let mut attributes = serde_json::to_value(usage).expect("plain data");
                attributes["stop"] = serde_json::to_value(stop).expect("plain data");
                Close {
                    body: Some(serde_json::to_value(message).expect("plain data")),
                    attributes: Some(attributes),
                    ..Close::new(run.call.id, Outcome::Ok)
                }
            }
            Err(reason) => Close {
                body: Some(json!(reason)),
                ..Close::new(run.call.id, Outcome::Error)
            },
        };
        Command::Act(Action::Close(close))
    }
}

/// The messages on the path the call was made from.
pub fn path(run: &Run) -> Result<Vec<Message>, String> {
    let Some(tip) = &run.call.from else {
        return Ok(Vec::new());
    };
    let nodes = run.host.path(&run.session, tip).map_err(say)?;
    let messages = nodes
        .into_iter()
        .map(|node| serde_json::from_value(node.body));
    messages.collect::<Result<_, _>>().map_err(say)
}

/// The provider sent nothing for the block's `stream_timeout`.
fn silent(llm: &Llm, backoff: Duration) -> Failed {
    Failed {
        reason: format!("the provider sent nothing for {:?}", llm.stream_timeout),
        retry: Some(backoff),
    }
}

fn retry_after(response: &Response) -> Option<Duration> {
    let seconds = response.headers().get("retry-after")?.to_str().ok()?;
    Some(Duration::from_secs(seconds.parse().ok()?))
}

/// The status and the provider's own error text.
async fn failure(response: Response) -> String {
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let error: Option<Value> = serde_json::from_str(&text).ok();
    let message = error
        .as_ref()
        .and_then(|error| error["error"]["message"].as_str())
        .map_or(text.trim(), |message| message);
    let message: String = message.chars().take(500).collect();
    format!("{status}: {message}")
}
