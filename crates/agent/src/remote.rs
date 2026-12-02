use std::collections::BTreeMap;
use std::time::Duration;

use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::RemoteExecutor;

/// Tries after the first, for a remote that can't be reached or fails.
const RETRIES: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(200);

/// Posts `body` to a remote, `what`, until it answers, and reads its
/// reply. A failure that can't be reached or is the remote's 5xx is tried
/// again. The reason it fails says only what went wrong.
pub async fn post<T: DeserializeOwned>(
    http: &reqwest::Client,
    what: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &Value,
    timeout: Option<Duration>,
) -> Result<T, String> {
    let mut tried = 0;
    loop {
        let mut request = http.post(url).json(body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let failed = match request.send().await {
            Ok(response) if response.status().is_success() => {
                return response.json().await.map_err(|error| match error {
                    error if error.is_timeout() => format!("{what} timed out"),
                    _ => format!("{what} sent an unreadable reply"),
                });
            }
            Ok(response) if response.status().is_server_error() => {
                format!("{what} answered {}", response.status())
            }
            Ok(response) => return Err(format!("{what} answered {}", response.status())),
            Err(error) if error.is_timeout() => return Err(format!("{what} timed out")),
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

/// Runs calls of `kind` on a remote executor: posts the session, the call,
/// its body and the attempt, and closes the call as the reply says.
pub struct Remote {
    pub kind: String,
    pub remote: RemoteExecutor,
    pub http: reqwest::Client,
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
        let asked = json!({
            "session": run.session, "call": run.call, "body": run.body, "attempt": run.attempt,
        });
        let close = match post::<Reply>(&self.http, &what, url, headers, &asked, None).await {
            Ok(reply) => Close {
                call: run.call.id,
                outcome: reply.outcome,
                body: reply.body,
                attributes: reply.attributes,
            },
            Err(reason) => Close {
                body: Some(json!(reason)),
                ..Close::new(run.call.id, Outcome::Error)
            },
        };
        Command::Act(Action::Close(close))
    }
}

/// Fails each call with why its executor could not be found.
pub struct Unfound(pub String);

#[async_trait]
impl Executor for Unfound {
    async fn run(&self, run: Run) -> Command {
        Command::Act(Action::Close(Close {
            body: Some(json!(self.0)),
            ..Close::new(run.call.id, Outcome::Error)
        }))
    }
}
