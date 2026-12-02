use std::collections::HashMap;
use std::sync::Arc;

use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, Branch, Close, Command, Decision, Event, Outcome};

use crate::config::{self, Config};
use crate::error::say;
use crate::{Catalog, MODEL, McpExecutor, TOOL, Tool, decide};

/// Runs decisions. Each runs the agent its branch names, as the catalog has
/// it now, with the branch's changes to its settings.
pub struct Worker {
    catalog: Arc<dyn Catalog>,
    mcp: Arc<McpExecutor>,
}

impl Worker {
    pub fn new(catalog: Arc<dyn Catalog>, mcp: Arc<McpExecutor>) -> Self {
        Self { catalog, mcp }
    }

    /// The actions, and the state to pass on: the branch's config.
    async fn decide(&self, run: &Run) -> Result<(Vec<Action>, Value), String> {
        let decision: Decision = serde_json::from_value(run.body.clone()).map_err(say)?;
        let (host, session) = (&run.host, &run.session);
        let branch = host.branch(session, &decision.branch).map_err(say)?;
        let branch = branch.ok_or("the branch is gone")?;
        let mut config = config::of(branch.state.as_ref());
        let opened = host.opened(session, &decision.current).map_err(say)?;
        let Some((start, Event::CallOpened { body, .. })) = opened else {
            return Ok((Vec::new(), json!({ "config": config })));
        };
        let actions = match body.get("config") {
            Some(change) => vec![configure(&mut config, change, &decision)],
            None => self.turn(run, &decision, &branch, start, &config).await?,
        };
        Ok((actions, json!({ "config": config })))
    }

    /// Reads the turn from where its request opened: up to the decision's
    /// range as context, then the range itself.
    async fn turn(
        &self,
        run: &Run,
        decision: &Decision,
        branch: &Branch,
        start: usize,
        config: &Config,
    ) -> Result<Vec<Action>, String> {
        let agent = self.catalog.agent(&branch.worker).await.map_err(say)?;
        let agent = agent.ok_or_else(|| format!("no agent is named {}", branch.worker))?;
        let servers = agent.mcp.clone();
        let template = config::apply(agent, config);
        let events = |since, until| {
            let events = run
                .host
                .events(&run.session, since, until, Some(&branch.name));
            events.map_err(say)
        };
        let context = events(start, decision.since)?;
        let new = events(decision.since, decision.until)?;
        let (tip, current) = (branch.tip.as_ref(), &decision.current);
        let mut actions = decide(&context, &new, tip, current, &template);
        let mut calls: Vec<_> = actions
            .iter_mut()
            .filter_map(|action| match action {
                Action::Call(call) if call.kind == MODEL || call.kind == TOOL => Some(call),
                _ => None,
            })
            .collect();
        if !calls.is_empty() {
            let (tools, offers) = self.tools(servers).await?;
            for call in &mut calls {
                if call.kind == MODEL {
                    call.body["tools"] = json!(tools);
                } else {
                    let name = call.body["name"].as_str().unwrap_or_default();
                    call.body["server"] = json!(offers.get(name));
                }
            }
        }
        Ok(actions)
    }

    /// The tools of `servers`, in the same order every time, by server, and
    /// the server that offers each.
    async fn tools(
        &self,
        mut servers: Vec<String>,
    ) -> Result<(Vec<Tool>, HashMap<String, String>), String> {
        servers.sort();
        let (mut tools, mut offers) = (Vec::new(), HashMap::new());
        for server in servers {
            for tool in self.mcp.tools(&server).await? {
                if let Some(first) = offers.insert(tool.name.clone(), server.clone()) {
                    let name = &tool.name;
                    return Err(format!("{first} and {server} both offer tool {name}"));
                }
                tools.push(tool);
            }
        }
        Ok((tools, offers))
    }
}

/// Merges a config request's change into `config`, and closes the request.
fn configure(config: &mut Config, change: &Value, decision: &Decision) -> Action {
    let (outcome, body) = match config::merge(config, change) {
        Ok(merged) => {
            *config = merged;
            (Outcome::Ok, Value::Object(config.clone()))
        }
        Err(reason) => (Outcome::Error, json!(reason)),
    };
    Action::Close(Close {
        body: Some(body),
        ..Close::new(decision.current.clone(), outcome)
    })
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        match self.decide(&run).await {
            Ok((actions, state)) => Command::Decide {
                call: run.call.id,
                actions,
                state: Some(state),
            },
            Err(reason) => Command::Act(Action::Close(Close {
                body: Some(json!(reason)),
                ..Close::new(run.call.id, Outcome::Error)
            })),
        }
    }
}
