use std::collections::HashMap;
use std::sync::Arc;

use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Decision, Event, Outcome};

use crate::{Catalog, McpExecutor, ModelCall, config, decide};

/// Runs decisions. Each runs the agent its branch names, as the catalog has
/// it now, with the tools of its servers.
pub struct Worker {
    catalog: Arc<dyn Catalog>,
    mcp: Arc<McpExecutor>,
}

impl Worker {
    pub fn new(catalog: Arc<dyn Catalog>, mcp: Arc<McpExecutor>) -> Self {
        Self { catalog, mcp }
    }

    /// Reads the turn from where its request opened: up to the decision's
    /// range as context, then the range itself.
    async fn decide(&self, run: &Run) -> Result<(Vec<Action>, Value), String> {
        let decision: Decision = serde_json::from_value(run.body.clone()).map_err(say)?;
        let (host, session, branch) = (&run.host, &run.session, &decision.branch);
        let branch = host.branch(session, branch).map_err(say)?;
        let branch = branch.ok_or("the branch is gone")?;
        let opened = host.opened(session, &decision.current).map_err(say)?;
        let (start, request) = match opened {
            Some((position, Event::CallOpened { body, .. })) => (position, body),
            _ => (decision.since, Value::Null),
        };
        // A request that changes the config may change the model block.
        let mut config = config::of(branch.state.as_ref());
        config.extend(request["config"].as_object().cloned().unwrap_or_default());
        let llm = config.get("llm").and_then(Value::as_str);
        let (template, servers) = self.agent(&branch.worker, llm).await?;
        let events = |since, until| host.events(session, since, until, Some(&branch.name));
        let context = events(start, decision.since).map_err(say)?;
        let new = events(decision.since, decision.until).map_err(say)?;
        let (tip, state) = (branch.tip.as_ref(), branch.state.as_ref());
        let current = &decision.current;
        Ok(decide(
            &context, &new, tip, current, state, &template, &servers,
        ))
    }

    /// Agent `name`'s model call, on model block `llm` if given, and the
    /// server that offers each of its tools. The call's provider is its
    /// block's, and its tools are in the same order every time, by server.
    async fn agent(
        &self,
        name: &str,
        llm: Option<&str>,
    ) -> Result<(ModelCall, HashMap<String, String>), String> {
        let agent = self.catalog.agent(name).await.map_err(say)?;
        let agent = agent.ok_or_else(|| format!("no agent is named {name}"))?;
        let block = llm.unwrap_or(&agent.llm).to_owned();
        let llm = self.catalog.llm(&block).await.map_err(say)?;
        let llm = llm.ok_or_else(|| format!("no llm is named {block}"))?;
        let mut names = agent.mcp.clone();
        names.sort();
        let (mut tools, mut servers) = (Vec::new(), HashMap::new());
        for server in names {
            for tool in self.mcp.tools(&server).await? {
                if let Some(first) = servers.insert(tool.name.clone(), server.clone()) {
                    return Err(format!(
                        "{first} and {server} both offer tool {}",
                        tool.name
                    ));
                }
                tools.push(tool);
            }
        }
        let template = ModelCall {
            llm: block,
            provider: llm.provider,
            model: agent.model,
            system: agent.system,
            tools,
            max_tokens: None,
            effort: agent.effort,
            cache_key: None,
            cache_ttl: None,
        };
        Ok((template, servers))
    }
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

fn say(error: impl std::fmt::Display) -> String {
    error.to_string()
}
