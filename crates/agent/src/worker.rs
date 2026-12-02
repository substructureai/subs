use std::collections::HashMap;

use actor_host::{Executor, Run, StoreError};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Decision, Outcome};

use crate::{Error, ModelCall, Tool, decide};

/// An agent. It answers each decision with its model call, `template`, as
/// the session's config changes it.
pub struct Worker {
    pub template: ModelCall,
    /// The server that offers each of the template's tools.
    pub servers: HashMap<String, String>,
}

impl Worker {
    /// An agent with the tools of `servers`, in order. Two of them may not
    /// offer one name.
    pub fn new(mut template: ModelCall, servers: Vec<(String, Vec<Tool>)>) -> Result<Self, Error> {
        let mut offered = HashMap::new();
        for (server, tools) in servers {
            for tool in tools {
                if let Some(first) = offered.insert(tool.name.clone(), server.clone()) {
                    return Err(Error::SameTool {
                        tool: tool.name,
                        first,
                        second: server,
                    });
                }
                template.tools.push(tool);
            }
        }
        Ok(Self {
            template,
            servers: offered,
        })
    }

    /// Reads the turn from where its request opened: up to the decision's
    /// range as context, then the range itself.
    fn decide(&self, run: &Run) -> Result<(Vec<Action>, Value), StoreError> {
        let decision: Decision = serde_json::from_value(run.body.clone())?;
        let (host, session, branch) = (&run.host, &run.session, &decision.branch);
        let tip = host.branch(session, branch)?.and_then(|branch| branch.tip);
        let opened = host.opened(session, &decision.current)?;
        let start = opened.map_or(decision.since, |(position, _)| position);
        let context = host.events(session, start, decision.since, Some(branch))?;
        let new = host.events(session, decision.since, decision.until, Some(branch))?;
        let current = &decision.current;
        Ok(decide(&context, &new, tip.as_ref(), current, self))
    }
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        match self.decide(&run) {
            Ok((actions, state)) => Command::Decide {
                call: run.call.id,
                actions,
                state: Some(state),
            },
            Err(error) => Command::Act(Action::Close(Close {
                body: Some(json!(error.to_string())),
                ..Close::new(run.call.id, Outcome::Error)
            })),
        }
    }
}
