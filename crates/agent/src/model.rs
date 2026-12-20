use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{Action, CallId, Close, Command, Outcome};
use substructure_host::{Blobs, Executor, Run};
use tokio::time::timeout;

use crate::blob::{shown, stored};
use crate::error::say;
use crate::{
    Catalog, Contents, Error, Llm, Message, ModelCall, Parser, Part, Price, Provider, Reply,
    Target, anthropic, fold, nodes, path, render,
};

/// Runs model calls.
pub const MODEL: &str = "model";

/// The code of a model call that failed because its request was too long
/// for the model's context.
pub const CONTEXT_OVERFLOW: &str = "context_overflow";

/// Anthropic's API version.
const VERSION: &str = "2023-06-01";

/// Runs `model` calls with the config of the path each is made from, on
/// the model block it names, as the catalog has it, with the files on the
/// path from the blobs.
/// A call closes with its token counts, and its cost at its model's price,
/// if the price covers them, or fails with `{message, code?}`, `code` for
/// a failure a worker may act on. OpenAI's API also serves OpenRouter.
pub struct ModelExecutor {
    http: reqwest::Client,
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
}

/// A call's request, and what its answer is priced and bound with.
struct Request {
    llm: Llm,
    body: Vec<u8>,
    price: Option<Price>,
    target: Target,
}

/// Why a try failed, its code if it has one, whether another could
/// succeed, how long the provider asked us to wait first, and whether
/// progress was sent, so another restarts it.
struct Failed {
    reason: String,
    code: Option<&'static str>,
    retry: bool,
    after: Option<Duration>,
    restart: bool,
}

impl Failed {
    fn new(reason: impl std::fmt::Display, retry: bool) -> Self {
        Self {
            reason: reason.to_string(),
            code: None,
            retry,
            after: None,
            restart: false,
        }
    }
}

/// A stream that ended early can be tried again.
impl From<Error> for Failed {
    fn from(error: Error) -> Self {
        let retry = matches!(error, Error::Unfinished(_));
        Failed::new(error, retry)
    }
}

impl ModelExecutor {
    pub fn new(catalog: Arc<dyn Catalog>, blobs: Arc<dyn Blobs>, http: reqwest::Client) -> Self {
        Self {
            http,
            catalog,
            blobs,
        }
    }

    /// The call's request.
    async fn request(&self, run: &Run) -> Result<Request, String> {
        let call = ModelCall::deserialize(&run.body).map_err(say)?;
        let from = run.call.from.as_ref();
        let nodes = nodes(run, from).await?;
        let config = fold(&nodes)?;
        let config = config.ok_or("the path has no config")?;
        let tenant = &run.owner.tenant;
        let llm = self.catalog.llm(tenant, &config.llm).await?;
        let llm = llm.ok_or_else(|| format!("no llm is named {}", config.llm))?;
        let profile = self
            .catalog
            .model(tenant, &config.llm, &config.model)
            .await?;
        let target = Target::new(&llm, &config)?;
        let path = path(&nodes)?;
        let contents = self.contents(tenant, &path).await?;
        let body = render(&path, &call, &config, &target, &contents).map_err(say)?;
        Ok(Request {
            llm,
            body,
            price: profile.price,
            target,
        })
    }

    /// Sends the call's request until it is answered, or fails for good,
    /// and what the answer cost, if its price is known. Its reasoning is
    /// bound to the request's system and tools.
    async fn call(&self, run: &Run) -> Result<(Reply, Option<f64>), Failed> {
        let request = self.request(run).await;
        let request = request.map_err(|reason| Failed::new(reason, false))?;
        let llm = &request.llm;
        let mut tried = 0;
        loop {
            tried += 1;
            let failed = match self.try_once(run, &request).await {
                Ok(mut reply) => {
                    for part in &mut reply.message.content {
                        if let Part::Reasoning { binding, .. } = part {
                            *binding = Some(request.target.binding.clone());
                        }
                    }
                    let cost = request.price.and_then(|price| price.cost(&reply.usage));
                    return Ok((reply, cost));
                }
                Err(failed) if failed.retry && tried <= llm.retries => failed,
                Err(failed) => return Err(failed),
            };
            if failed.restart {
                let restart = json!({"restart": true});
                run.host.progress(&run.session, &run.call.id, restart);
            }
            let backoff = Duration::from_millis(500).saturating_mul(2u32.saturating_pow(tried - 1));
            let wait = failed.after.unwrap_or(backoff).min(llm.max_retry_wait);
            tokio::time::sleep(wait).await;
        }
    }

    /// The bytes of `tenant`'s blobs shown on `path`, by hash.
    async fn contents(&self, tenant: &str, path: &[Message]) -> Result<Contents, String> {
        let mut contents = Contents::new();
        let parts = path.iter().flat_map(|message| &message.content);
        let parts = parts.filter(|part| shown(part));
        for hash in parts.filter_map(Part::blob) {
            if !contents.contains_key(hash) {
                let bytes = stored(&*self.blobs, tenant, hash).await?;
                contents.insert(hash.clone(), bytes);
            }
        }
        Ok(contents)
    }

    /// Sends the request once, and sends its deltas as progress.
    async fn try_once(&self, run: &Run, request: &Request) -> Result<Reply, Failed> {
        let llm = &request.llm;
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(failure(response).await);
        }

        let mut streamed = false;
        let read = async {
            let mut parser = Parser::new(llm.provider);
            let mut line = |line: &[u8]| -> Result<(), Failed> {
                let line = String::from_utf8_lossy(line);
                for delta in parser.line(line.trim_end_matches(['\r', '\n']))? {
                    let delta = serde_json::to_value(delta).map_err(|e| Failed::new(e, false))?;
                    run.host.progress(&run.session, &run.call.id, delta);
                    streamed = true;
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
            parser.finish().map_err(Failed::from)
        };
        let read = read.await;
        read.map_err(|failed| Failed {
            restart: streamed,
            ..failed
        })
    }

    async fn send(
        &self,
        Request {
            llm, body, target, ..
        }: &Request,
    ) -> Result<Response, Failed> {
        let path = match llm.provider {
            Provider::Anthropic => "/messages",
            Provider::Openai => "/chat/completions",
        };
        let url = format!("{}{path}", llm.url());
        let mut request = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .body(body.to_vec());
        for (name, value) in &llm.headers.0 {
            request = request.header(name, value);
        }
        let request = match llm.provider {
            Provider::Anthropic => request.header("anthropic-version", VERSION),
            Provider::Openai => request,
        };
        let request = match (&llm.key, &llm.provider) {
            (None, _) => request,
            (Some(key), Provider::Anthropic) => request.header("x-api-key", &key.0),
            (Some(key), Provider::Openai) => request.bearer_auth(&key.0),
        };
        let request = match target.drop_block {
            true => request.header("anthropic-beta", anthropic::BINDING_BETA),
            false => request,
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
        let answered = self.call(&run).await.and_then(|(reply, cost)| {
            answer(&run.call.id, reply, cost).map_err(|error| Failed::new(error, false))
        });
        let close = match answered {
            Ok((body, attributes)) => Close {
                body: Some(body),
                attributes: Some(attributes),
                ..Close::new(run.call.id, Outcome::Ok)
            },
            Err(Failed { reason, code, .. }) => Close::failed(run.call.id, reason, code),
        };
        Command::Act(Action::Close(close))
    }
}

/// A reply's message, and its usage, stop and cost as attributes.
fn answer(
    call: &CallId,
    Reply {
        message,
        stop,
        usage,
        input_transformations,
    }: Reply,
    cost: Option<f64>,
) -> serde_json::Result<(Value, Value)> {
    let mut attributes = serde_json::to_value(usage)?;
    attributes["stop"] = serde_json::to_value(stop)?;
    if let Some(cost) = cost {
        attributes["cost"] = Value::from(cost);
    }
    if !input_transformations.is_empty() {
        let changed = json!(input_transformations);
        tracing::warn!(%call, %changed, "the provider changed the request");
        attributes["input_transformations"] = changed;
    }
    Ok((serde_json::to_value(message)?, attributes))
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

/// The status and the provider's own error text, its code if it is one a
/// worker may act on, and whether and when to try again.
async fn failure(response: Response) -> Failed {
    let status = response.status();
    let busy = status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error();
    let after = retry_after(&response);
    let text = response.text().await.unwrap_or_default();
    let error: Value = serde_json::from_str(&text).unwrap_or_default();
    let error = &error["error"];
    let message = error["message"].as_str().unwrap_or(text.trim());
    let overflow = status == StatusCode::BAD_REQUEST && overflowed(error, message);
    let message: String = message.chars().take(500).collect();
    Failed {
        after,
        code: overflow.then_some(CONTEXT_OVERFLOW),
        ..Failed::new(format!("{status}: {message}"), busy)
    }
}

/// The error says the request was too long for the model's context, as
/// Anthropic, OpenAI and OpenRouter each say it, or as the provider
/// OpenRouter passes on says it in `metadata.raw`.
fn overflowed(error: &Value, message: &str) -> bool {
    let said = [
        "prompt is too long",
        "exceed context limit",
        "maximum context length",
        "context_length_exceeded",
    ];
    let raw = error["metadata"]["raw"].as_str().unwrap_or_default();
    error["code"] == "context_length_exceeded"
        || said
            .iter()
            .any(|said| message.contains(said) || raw.contains(said))
}
