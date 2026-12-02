use std::sync::Arc;
use std::time::Duration;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};
use tokio::time::timeout;

use crate::blob::{shown, unstored};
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

/// Why a try failed, whether another could succeed, and how long the
/// provider asked us to wait first.
struct Failed {
    reason: String,
    retry: bool,
    after: Option<Duration>,
}

impl Failed {
    fn new(reason: impl std::fmt::Display, retry: bool) -> Self {
        Self {
            reason: reason.to_string(),
            retry,
            after: None,
        }
    }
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
        let llm = self.catalog.llm(&call.llm).await?;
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
            let mut streamed = false;
            let failed = match self.try_once(run, &llm, &body, &mut streamed).await {
                Ok(reply) => return Ok(reply),
                Err(failed) if failed.retry && tried <= llm.retries => failed,
                Err(failed) => return Err(failed.reason),
            };
            if streamed {
                let restart = json!({"restart": true});
                run.host.progress(&run.session, &run.call.id, restart);
            }
            let backoff = Duration::from_millis(500).saturating_mul(2u32.saturating_pow(tried - 1));
            let wait = failed.after.unwrap_or(backoff).min(llm.max_retry_wait);
            tokio::time::sleep(wait).await;
        }
    }

    /// The bytes of the blobs shown on `path`, by hash.
    async fn contents(&self, path: &[Message]) -> Result<Contents, String> {
        let mut contents = Contents::new();
        let parts = path.iter().flat_map(|message| &message.content);
        let parts = parts.filter(|part| shown(part));
        let hashes = parts.filter_map(|part| match part {
            Part::Blob { hash, .. } => Some(hash),
            Part::Text { blob, .. } => blob.as_ref(),
            _ => None,
        });
        for hash in hashes {
            if !contents.contains_key(hash) {
                let found = self.blobs.get(hash).await.map_err(say)?;
                let bytes = found.ok_or_else(|| say(unstored(hash)))?;
                contents.insert(hash.clone(), bytes);
            }
        }
        Ok(contents)
    }

    /// Sends the request once. `streamed` says whether it sent progress.
    async fn try_once(
        &self,
        run: &Run,
        llm: &Llm,
        body: &[u8],
        streamed: &mut bool,
    ) -> Result<Reply, Failed> {
        let response = self.send(llm, body).await?;
        let status = response.status();
        if !status.is_success() {
            let busy = status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error();
            let after = retry_after(&response);
            return Err(Failed {
                after,
                ..Failed::new(failure(response).await, busy)
            });
        }

        let failed = |error: Error| {
            let retry = matches!(error, Error::Unfinished(_));
            Failed::new(error, retry)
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
                *streamed = true;
            }
            Ok(())
        };
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        while let Some(chunk) = timeout(llm.stream_timeout, stream.next())
            .await
            .map_err(|_| silent(llm))?
        {
            let chunk = chunk.map_err(|error| Failed::new(error.without_url(), true))?;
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

    async fn send(&self, llm: &Llm, body: &[u8]) -> Result<Response, Failed> {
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
        let sent = sent.map_err(|_| silent(llm))?;
        sent.map_err(|error| {
            let retry = !error.is_builder();
            Failed::new(error.without_url(), retry)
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
fn silent(llm: &Llm) -> Failed {
    let reason = format!("the provider sent nothing for {:?}", llm.stream_timeout);
    Failed::new(reason, true)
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
