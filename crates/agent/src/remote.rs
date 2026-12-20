use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::StatusCode;
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome, Time};
use substructure_host::{Blobs, Executor, Run};
use tokio::time::Instant;

use crate::error::say;
use crate::{Connections, Headers, Part, RemoteExecutor, close_with_parts};

/// Tries after the first, for a remote that can't be reached or fails.
const RETRIES: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(200);

/// Asks remotes over HTTP. It follows no redirects, so their headers go
/// only where their settings say, and reads replies of at most
/// `max_reply` bytes.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    max_reply: u64,
}

impl Client {
    pub fn new(max_reply: u64) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        Ok(Self { http, max_reply })
    }

    /// Posts `body` to a remote, `what`, until it answers or `deadline`
    /// passes, and reads its reply. One that can't be reached or answers
    /// 5xx is tried again. It fails `timed_out` or `error`, with a reason
    /// that says only what went wrong.
    pub async fn post<T: DeserializeOwned>(
        &self,
        what: &str,
        url: &str,
        headers: &Headers,
        body: &Value,
        deadline: Instant,
    ) -> Result<T, (Outcome, String)> {
        let tries = self.tries(what, url, headers, body);
        match tokio::time::timeout_at(deadline, tries).await {
            Ok(reply) => reply.map_err(|reason| (Outcome::Error, reason)),
            Err(_) => Err((Outcome::TimedOut, format!("{what} timed out"))),
        }
    }

    /// Gets a public document, `what`, at `url` by `deadline`: none if it
    /// answers 4xx or a redirect, or with what is not JSON; an error if it
    /// can't be reached, is busy, answers 5xx or runs out of time.
    pub async fn get(
        &self,
        what: &str,
        url: &str,
        deadline: Instant,
    ) -> Result<Option<Value>, String> {
        let get = async {
            let response = self.http.get(url).send().await;
            let response = response.map_err(|_| format!("could not reach {what}"))?;
            let status = response.status();
            if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                return Err(format!("{what} answered {status}"));
            }
            match status.is_success() {
                true => Ok(self.read(what, response).await.ok()),
                false => Ok(None),
            }
        };
        let got = tokio::time::timeout_at(deadline, get).await;
        got.map_err(|_| format!("{what} timed out"))?
    }

    async fn tries<T: DeserializeOwned>(
        &self,
        what: &str,
        url: &str,
        headers: &Headers,
        body: &Value,
    ) -> Result<T, String> {
        let mut tried = 0;
        loop {
            let mut request = self.http.post(url).json(body);
            for (name, value) in &headers.0 {
                request = request.header(name, value);
            }
            let failed = match request.send().await {
                Ok(response) if response.status().is_success() => {
                    return self.read(what, response).await;
                }
                Ok(response) if response.status().is_server_error() => {
                    format!("{what} answered {}", response.status())
                }
                Ok(response) => return Err(format!("{what} answered {}", response.status())),
                Err(error) if error.is_builder() => {
                    return Err(format!("{what}'s settings are invalid"));
                }
                Err(_) => format!("could not reach {what}"),
            };
            if tried == RETRIES {
                return Err(failed);
            }
            tokio::time::sleep(BACKOFF * 2u32.pow(tried)).await;
            tried += 1;
        }
    }

    async fn read<T: DeserializeOwned>(
        &self,
        what: &str,
        response: reqwest::Response,
    ) -> Result<T, String> {
        let too_big = || format!("{what} sent a reply over {} bytes", self.max_reply);
        let unreadable = || format!("{what} sent an unreadable reply");
        if response.content_length() > Some(self.max_reply) {
            return Err(too_big());
        }
        let mut reply = Vec::new();
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|_| unreadable())?;
            if (reply.len() + chunk.len()) as u64 > self.max_reply {
                return Err(too_big());
            }
            reply.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&reply).map_err(|_| unreadable())
    }
}

/// Runs calls of `kind` on a remote executor: posts the session, the call,
/// its body and the attempt, and closes the call as the reply says, by the
/// remote's timeout or the call's deadline, whichever is sooner. A body of
/// text or parts closes as parts, its text over `max_text_part` bytes kept
/// in `blobs`.
pub struct Remote {
    pub kind: String,
    pub remote: RemoteExecutor,
    pub client: Client,
    pub blobs: Arc<dyn Blobs>,
    pub max_text_part: u64,
    pub connections: Arc<Connections>,
}

#[derive(Deserialize)]
struct Reply {
    outcome: Outcome,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    attributes: Option<Value>,
}

#[async_trait]
impl Executor for Remote {
    async fn run(&self, run: Run) -> Command {
        let what = format!("executor {}", self.kind);
        let (url, headers) = (&self.remote.url, &self.remote.headers);
        let deadline = by(run.call.deadline, self.remote.timeout);
        let call = serde_json::to_value(&run.call).map_err(say);
        let owner = self.connections.owner(&run.owner).await;
        let (call, owner) = match (call, owner) {
            (Ok(call), Ok(owner)) => (call, owner),
            (Err(error), _) | (_, Err(error)) => {
                return Command::Act(Action::Close(Close::failed(run.call.id, error, None)));
            }
        };
        let asked = json!({
            "session": run.session, "owner": owner, "call": call, "body": run.body,
            "attempt": run.attempt,
        });
        let (id, tenant) = (run.call.id, &run.owner.tenant);
        let close = match self
            .client
            .post::<Reply>(&what, url, headers, &asked, deadline)
            .await
        {
            Ok(Reply {
                outcome,
                body,
                attributes,
            }) => {
                let close = match parts(&body) {
                    Some(parts) => {
                        let (blobs, max) = (&*self.blobs, self.max_text_part);
                        close_with_parts(blobs, tenant, max, id, outcome, parts).await
                    }
                    None => Close {
                        body,
                        ..Close::new(id, outcome)
                    },
                };
                Close {
                    attributes,
                    ..close
                }
            }
            Err((outcome, reason)) => Close {
                outcome,
                ..Close::failed(id, reason, None)
            },
        };
        Command::Act(Action::Close(close))
    }
}

/// A body of text, or of parts, as parts.
fn parts(body: &Option<Value>) -> Option<Vec<Part>> {
    match body.as_ref()? {
        Value::String(text) => Some(vec![Part::text(text)]),
        body => Vec::deserialize(body).ok(),
    }
}

/// `timeout` from now, or `deadline` if sooner.
fn by(deadline: Option<Time>, timeout: Duration) -> Instant {
    let now = Time::now().0;
    let left = deadline.map(|Time(at)| Duration::from_millis(at.saturating_sub(now)));
    Instant::now() + left.map_or(timeout, |left| left.min(timeout))
}
