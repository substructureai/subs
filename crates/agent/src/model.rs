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
    Catalog, Contents, Error, Llm, Message, ModelCall, Parser, Part, Price, Provider, Reply, Stop,
    Target, anthropic, fold, nodes, path, render,
};

/// Runs model calls.
pub const MODEL: &str = "model";

/// The code of a model call that failed because its request was too long
/// for the model's context.
pub const CONTEXT_OVERFLOW: &str = "context_overflow";

/// The code of a model call whose output token limit was used before it
/// answered.
pub const OUTPUT_LIMIT: &str = "output_limit";

/// Anthropic's API version.
const VERSION: &str = "2023-06-01";

/// Runs `model` calls with the config of the path each is made from, on
/// the model block it names, as the catalog has it, with the files on the
/// path from the blobs.
/// A call closes with its token counts, and its cost as the provider says,
/// or else at its model's price, if the price covers them, or fails with `{message, code?}`, `code` for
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
    max_tokens: Option<u64>,
}

/// Why a try failed, its code if it has one, whether another could
/// succeed, how long the provider asked us to wait first, and the
/// attributes of the reply it got, if it got one.
struct Failed {
    reason: String,
    code: Option<&'static str>,
    retry: bool,
    after: Option<Duration>,
    attributes: Option<Value>,
}

impl Failed {
    fn new(reason: impl std::fmt::Display, retry: bool) -> Self {
        Self {
            reason: reason.to_string(),
            code: None,
            retry,
            after: None,
            attributes: None,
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
            max_tokens: config.max_tokens,
        })
    }

    /// Sends the call's request until it is answered, or fails for good:
    /// the answer's message, and its attributes, whose cost, if its price is
    /// known, counts an empty response before it. Its reasoning is bound to
    /// the request's system and tools.
    async fn call(&self, run: &Run) -> Result<(Message, Value), Failed> {
        let request = self.request(run).await;
        let request = request.map_err(|reason| Failed::new(reason, false))?;
        let llm = &request.llm;
        let mut tried = 0;
        let mut emptied = None;
        loop {
            tried += 1;
            let failed = match self.try_once(run, &request).await {
                Ok(mut reply) => {
                    // OpenRouter gives a tool call cut off as a whole one.
                    let used = |max| reply.usage.output >= max;
                    if reply.stop != Stop::Refusal && request.max_tokens.is_some_and(used) {
                        reply.stop = Stop::MaxTokens;
                    }
                    for part in &mut reply.message.content {
                        if let Part::Reasoning { binding, .. } = part {
                            *binding = Some(request.target.binding.clone());
                        }
                    }
                    let priced = || request.price.and_then(|price| price.cost(&reply.usage));
                    let cost = reply
                        .cost
                        .or_else(priced)
                        .map(|cost| cost + emptied.unwrap_or_default());
                    let attributes = attributes(&run.call.id, &reply, cost);
                    let attributes = attributes.map_err(|error| Failed::new(error, false))?;
                    let Some(failed) = no_answer(&reply, request.max_tokens) else {
                        return Ok((reply.message, attributes));
                    };
                    let retry = failed.retry && emptied.is_none();
                    emptied = Some(cost.unwrap_or_default());
                    Failed {
                        retry,
                        attributes: Some(attributes),
                        ..failed
                    }
                }
                Err(failed) => failed,
            };
            if !failed.retry || tried > llm.retries {
                return Err(failed);
            }
            let restart = json!({"restart": true});
            run.host.progress(&run.session, &run.call.id, restart);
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

        let mut parser = Parser::new(llm.provider);
        let mut line = |line: &[u8]| -> Result<(), Failed> {
            let line = String::from_utf8_lossy(line);
            for delta in parser.line(line.trim_end_matches(['\r', '\n']))? {
                let delta = serde_json::to_value(delta).map_err(|e| Failed::new(e, false))?;
                run.host.progress(&run.session, &run.call.id, delta);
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
        let answered = self.call(&run).await.and_then(|(message, attributes)| {
            let body = serde_json::to_value(message);
            let body = body.map_err(|error| Failed::new(error, false))?;
            Ok((body, attributes))
        });
        let close = match answered {
            Ok((body, attributes)) => Close {
                body: Some(body),
                attributes: Some(attributes),
                ..Close::new(run.call.id, Outcome::Ok)
            },
            Err(failed) => Close {
                attributes: failed.attributes,
                ..Close::failed(run.call.id, failed.reason, failed.code)
            },
        };
        Command::Act(Action::Close(close))
    }
}

/// Why `reply` is no answer, if it is none: the provider refused, or it
/// says nothing, which only another try could mend, unless it used the
/// `max_tokens` it had.
fn no_answer(reply: &Reply, max_tokens: Option<u64>) -> Option<Failed> {
    match reply.stop {
        Stop::Refusal => Some(Failed::new("response stopped due to safety reasons", false)),
        _ if !reply.message.says_nothing() => None,
        Stop::MaxTokens => Some(Failed {
            code: Some(OUTPUT_LIMIT),
            ..Failed::new(over_limit(max_tokens), false)
        }),
        _ => Some(Failed::new("the model returned an empty response", true)),
    }
}

/// Says a response was more than `max_tokens`.
pub fn over_limit(max_tokens: Option<u64>) -> String {
    let limit = max_tokens.map(|limit| {
        let digits = limit.to_string();
        let groups = digits.as_bytes().rchunks(3).rev();
        let groups: Vec<_> = groups.map(String::from_utf8_lossy).collect();
        format!("{} ", groups.join(","))
    });
    let limit = limit.unwrap_or_default();
    format!("response exceeded the {limit}output token maximum")
}

/// A reply's usage, stop and cost.
fn attributes(call: &CallId, reply: &Reply, cost: Option<f64>) -> serde_json::Result<Value> {
    let mut attributes = serde_json::to_value(reply.usage)?;
    attributes["stop"] = serde_json::to_value(&reply.stop)?;
    if let Some(cost) = cost {
        attributes["cost"] = Value::from(cost);
    }
    if !reply.input_transformations.is_empty() {
        let changed = json!(reply.input_transformations);
        tracing::warn!(%call, %changed, "the provider changed the request");
        attributes["input_transformations"] = changed;
    }
    Ok(attributes)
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
