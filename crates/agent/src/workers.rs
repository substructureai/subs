use std::sync::Arc;

use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{Action, Command, Decision};

use crate::error::say;
use crate::remote::post;
use crate::{Base, Catalog, RemoteWorker, command};

/// Runs each decision on the worker its branch's agent names: `default`,
/// or a remote worker as the catalog has it now. A branch whose agent the
/// catalog has not is the default worker's to refuse.
pub struct Workers {
    default: Arc<dyn Executor>,
    catalog: Arc<dyn Catalog>,
    http: reqwest::Client,
}

/// A remote worker's answer. With no state, the base's is kept, if any.
#[derive(Deserialize)]
struct Reply {
    actions: Vec<Action>,
    #[serde(default)]
    state: Option<Value>,
}

impl Workers {
    pub fn new(
        default: Arc<dyn Executor>,
        catalog: Arc<dyn Catalog>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            default,
            catalog,
            http,
        }
    }

    /// The remote worker, and its name, that decides for `run`, unless it
    /// is the default.
    async fn remote(&self, run: &Run) -> Result<Option<(String, RemoteWorker)>, String> {
        let decision: Decision = serde_json::from_value(run.body.clone()).map_err(say)?;
        let branch = run.host.branch(&run.session, &decision.branch);
        let branch = branch.map_err(say)?.ok_or("the branch is gone")?;
        let Some(agent) = self.catalog.agent(&branch.worker).await? else {
            return Ok(None);
        };
        if agent.worker == "default" {
            return Ok(None);
        }
        let remote = self.catalog.worker(&agent.worker).await?;
        let remote = remote.ok_or_else(|| format!("no worker is named {}", agent.worker))?;
        Ok(Some((agent.worker, remote)))
    }

    /// Posts the session and the decision, with the base's proposal if it
    /// has one, and decides as the reply says.
    async fn ask(&self, run: Run, name: &str, remote: RemoteWorker) -> Command {
        let mut asked = json!({"session": run.session, "decision": run.body});
        let mut state = None;
        if remote.base == Some(Base::Default) {
            match self.default.run(run.clone()).await {
                Command::Decide {
                    actions,
                    state: proposed,
                    ..
                } => {
                    asked["proposal"] = json!(actions);
                    state = proposed;
                }
                failed => return failed,
            }
        }
        let (url, headers, timeout) = (&remote.url, &remote.headers, Some(remote.timeout));
        let what = format!("worker {name}");
        match post::<Reply>(&self.http, &what, url, headers, &asked, timeout).await {
            Ok(reply) => Command::Decide {
                call: run.call.id,
                actions: reply.actions,
                state: reply.state.or(state),
            },
            Err(reason) => command(&run, Err(reason)),
        }
    }
}

#[async_trait]
impl Executor for Workers {
    async fn run(&self, run: Run) -> Command {
        match self.remote(&run).await {
            Ok(Some((name, remote))) => self.ask(run, &name, remote).await,
            Ok(None) => self.default.run(run).await,
            Err(reason) => command(&run, Err(reason)),
        }
    }
}
