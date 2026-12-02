use std::time::Duration;

use actor_host::{Executor, Run};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::{Message, ModelCall, Parser, Provider, Reply, render};

/// Tries per request, when the provider is busy or unreachable.
const TRIES: u32 = 4;

/// A provider's API: its base URL, such as `https://api.anthropic.com/v1`,
/// and key.
pub struct Api {
    pub base_url: String,
    pub key: String,
}

/// Runs `model` calls. OpenAI's API also serves OpenRouter.
pub struct ModelExecutor {
    http: reqwest::Client,
    anthropic: Option<Api>,
    openai: Option<Api>,
}

impl ModelExecutor {
    pub fn new(anthropic: Option<Api>, openai: Option<Api>) -> Self {
        Self {
            http: reqwest::Client::new(),
            anthropic,
            openai,
        }
    }

    async fn call(&self, run: &Run) -> Result<Reply, String> {
        let call: ModelCall = serde_json::from_value(run.body.clone()).map_err(say)?;
        let body = render(&path(run)?, &call).map_err(say)?;
        let response = self.send(call.provider, body).await?;

        let mut parser = Parser::new(call.provider);
        let mut line = |line: &[u8]| {
            let line = String::from_utf8_lossy(line);
            for delta in parser
                .line(line.trim_end_matches(['\r', '\n']))
                .map_err(say)?
            {
                let delta = serde_json::to_value(delta).expect("plain data");
                run.host.progress(&run.session, &run.call.id, delta);
            }
            Ok::<_, String>(())
        };
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        while let Some(chunk) = stream.next().await {
            buffer.extend_from_slice(&chunk.map_err(|e| say(e.without_url()))?);
            while let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                let rest = buffer.split_off(end + 1);
                line(&buffer)?;
                buffer = rest;
            }
        }
        line(&buffer)?;
        parser.finish().map_err(say)
    }

    /// Posts `body`, trying again on 429, 5xx and failed connections.
    async fn send(&self, provider: Provider, body: Vec<u8>) -> Result<Response, String> {
        let (api, path) = match provider {
            Provider::Anthropic => (&self.anthropic, "/messages"),
            Provider::Openai => (&self.openai, "/chat/completions"),
        };
        let api = api.as_ref().ok_or(format!("no API for {provider:?}"))?;
        let url = format!("{}{path}", api.base_url.trim_end_matches('/'));
        let mut tried = 0;
        loop {
            tried += 1;
            let request = self
                .http
                .post(&url)
                .header("content-type", "application/json")
                .body(body.clone());
            let request = match provider {
                Provider::Anthropic => request
                    .header("x-api-key", &api.key)
                    .header("anthropic-version", "2023-06-01"),
                Provider::Openai => request.bearer_auth(&api.key),
            };
            let backoff = Duration::from_secs(1 << (tried - 1));
            let wait = match request.send().await {
                Ok(response) if response.status().is_success() => return Ok(response),
                Ok(response) if busy(response.status()) && tried < TRIES => {
                    retry_after(&response).unwrap_or(backoff)
                }
                Ok(response) => return Err(failure(response).await),
                Err(_) if tried < TRIES => backoff,
                Err(error) => return Err(say(error.without_url())),
            };
            tokio::time::sleep(wait).await;
        }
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
fn path(run: &Run) -> Result<Vec<Message>, String> {
    let Some(tip) = &run.call.from else {
        return Ok(Vec::new());
    };
    let nodes = run.host.path(&run.session, tip).map_err(say)?;
    let messages = nodes
        .into_iter()
        .map(|node| serde_json::from_value(node.body));
    messages.collect::<Result<_, _>>().map_err(say)
}

fn say(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn busy(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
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
