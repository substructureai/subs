use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Decision};
use substructure_host::{Executor, Run};
use tokio::time::Instant;

use crate::error::say;
use crate::remote::Client;
use crate::{Catalog, Connections, DEFAULT, command, enter};

/// Runs each decision on the worker its branch names: `default`, or a
/// remote worker as the catalog has it now. The actions decided enter as
/// [`enter`] has them; refused, the decision fails.
pub struct DecideExecutor {
    pub default: Arc<dyn Executor>,
    pub catalog: Arc<dyn Catalog>,
    pub client: Client,
    pub connections: Arc<Connections>,
}

#[derive(Deserialize)]
struct Reply {
    actions: Vec<Action>,
    #[serde(default)]
    state: Option<Value>,
}

impl DecideExecutor {
    /// Asks the remote worker that decides for `run`, unless it is the
    /// default. It is sent the session and its owner, with its connections, the decision, the
    /// events in its range that concern its branch, where its request
    /// opened, the branch's tip, worker and state as they are when it is
    /// asked, and the default worker's proposal: null, with why, if it
    /// fails. The reply's state replaces the branch's, and none keeps it.
    async fn ask(&self, run: &Run) -> Result<Option<Command>, String> {
        let decision: Decision = serde_json::from_value(run.body.clone()).map_err(say)?;
        let branch = run.host.branch(&run.session, &decision.branch).await;
        let branch = branch.map_err(say)?.ok_or("the branch is gone")?;
        let name = branch.worker;
        if name == DEFAULT {
            return Ok(None);
        }
        let remote = self.catalog.worker(&run.owner.tenant, &name).await?;
        let remote = remote.ok_or_else(|| format!("no worker is named {name}"))?;
        let deadline = Instant::now() + remote.timeout;
        let events = run.host.events(
            &run.session,
            decision.since,
            decision.until,
            Some(&decision.branch),
        );
        let events = serde_json::to_value(events.await.map_err(say)?).map_err(say)?;
        let owner = self.connections.owner(&run.owner).await?;
        let mut asked = json!({
            "session": run.session, "owner": owner, "decision": run.body, "events": events,
        });
        asked["proposal"] = match self.default.run(run.clone()).await {
            Command::Decide { actions, .. } => serde_json::to_value(actions).map_err(say)?,
            failed => {
                if let Command::Act(Action::Close(Close {
                    body: Some(body), ..
                })) = failed
                {
                    asked["proposal_error"] = body["message"].clone();
                }
                Value::Null
            }
        };
        let opened = run.host.opened(&run.session, &decision.current).await;
        asked["current_since"] = json!(opened.map_err(say)?.map(|(at, _)| at));
        let branch = run.host.branch(&run.session, &decision.branch).await;
        let branch = branch.map_err(say)?.ok_or("the branch is gone")?;
        let state = branch.state;
        asked["branch"] = json!({"tip": branch.tip, "worker": branch.worker, "state": state});
        let (url, headers, what) = (&remote.url, &remote.headers, format!("worker {name}"));
        let reply = self
            .client
            .post::<Reply>(&what, url, headers, &asked, deadline);
        let reply = reply.await.map_err(|(_, reason)| reason)?;
        Ok(Some(Command::Decide {
            call: run.call.id.clone(),
            actions: reply.actions,
            state: reply.state.or(state),
        }))
    }
}

#[async_trait]
impl Executor for DecideExecutor {
    async fn run(&self, run: Run) -> Command {
        let decided = match self.ask(&run).await {
            Ok(Some(decided)) => decided,
            Ok(None) => self.default.run(run.clone()).await,
            Err(reason) => return command(&run, Err(reason)),
        };
        let Command::Decide {
            call,
            actions,
            state,
        } = decided
        else {
            return decided;
        };
        match enter(&*self.catalog, &run.owner.tenant, actions).await {
            Ok(actions) => Command::Decide {
                call,
                actions,
                state,
            },
            Err(reason) => command(&run, Err(reason)),
        }
    }
}
