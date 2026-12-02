use std::collections::HashMap;
use std::time::Duration;

use actor_host::{Executor, Run};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::{Error, Message, ModelCall, Parser, Provider, Reply, render};

/// Tries per call, when the provider is busy, unreachable or cut off.
const TRIES: u32 = 4;
/// The longest a provider may ask us to wait.
const MOST_WAIT: Duration = Duration::from_secs(60);
/// How long a stream may go without a byte.
const SILENCE: Duration = Duration::from_secs(300);

/// A model block: the provider its API speaks, its base URL, such as
/// `https://api.anthropic.com/v1`, and key.
pub struct Llm {
    pub provider: Provider,
    pub base_url: String,
    pub key: String,
}

/// Runs `model` calls on the model blocks they name. OpenAI's API also
/// serves OpenRouter.
pub struct ModelExecutor {
    http: reqwest::Client,
    llms: HashMap<String, Llm>,
}

/// Why a try failed, and how long to wait before the next, if one could
/// succeed.
struct Failed {
    reason: String,
    retry: Option<Duration>,
}

impl ModelExecutor {
    pub fn new(llms: HashMap<String, Llm>) -> Self {
        let http = reqwest::Client::builder().read_timeout(SILENCE).build();
        Self {
            http: http.expect("an HTTP client"),
            llms,
        }
    }

    /// Sends the call's request until it is answered, or fails for good.
    async fn call(&self, run: &Run) -> Result<Reply, String> {
        let call: ModelCall = serde_json::from_value(run.body.clone()).map_err(say)?;
        let Some(llm) = self.llms.get(&call.llm) else {
            return Err(format!("no llm is named {}", call.llm));
        };
        if llm.provider != call.provider {
            return Err(format!("llm {} is not {:?}", call.llm, call.provider));
        }
        let body = render(&path(run)?, &call).map_err(say)?;
        let mut tried = 0;
        loop {
            tried += 1;
            let backoff = Duration::from_millis(500 << (tried - 1));
            match self.try_once(run, llm, &body, backoff).await {
                Ok(reply) => return Ok(reply),
                Err(Failed {
                    retry: Some(wait), ..
                }) if tried < TRIES => tokio::time::sleep(wait).await,
                Err(failed) => return Err(failed.reason),
            }
        }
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
            let wait = retry_after(&response).unwrap_or(backoff).min(MOST_WAIT);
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
        while let Some(chunk) = stream.next().await {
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
        let url = format!("{}{path}", llm.base_url.trim_end_matches('/'));
        let request = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .body(body.to_vec());
        let request = match llm.provider {
            Provider::Anthropic => request
                .header("x-api-key", &llm.key)
                .header("anthropic-version", "2023-06-01"),
            Provider::Openai => request.bearer_auth(&llm.key),
        };
        request.send().await.map_err(|error| Failed {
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
