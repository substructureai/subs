use actor_host::{Executor, Run, StoreError};
use async_trait::async_trait;
use serde_json::json;
use substructure::{Action, Branch, Close, Command, Decision, Event, Outcome, Position};

use crate::{ModelCall, TOOL, decide};

/// How far back each read goes when a decision needs earlier events.
const PAGE: Position = 256;

/// The default worker. It answers each decision with the agent's model
/// call, `template`.
pub struct Worker {
    pub template: ModelCall,
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        let decision: Decision = serde_json::from_value(run.body.clone()).expect("a decision");
        match read(&run, &decision) {
            Ok((events, branch)) => Command::Decide {
                call: run.call.id,
                actions: decide(&events, &branch, &self.template),
            },
            Err(error) => Command::Act(Action::Close(Close {
                body: Some(json!(error.to_string())),
                ..Close::new(run.call.id, Outcome::Error)
            })),
        }
    }
}

/// The branch, and the decision's events. When a tool call closed, the
/// events reach back to the tip's append, so the round's calls and every
/// result are in view.
fn read(run: &Run, decision: &Decision) -> Result<(Vec<Event>, Branch), StoreError> {
    let (host, session, name) = (&run.host, &run.session, &decision.branch);
    let branch = host.branch(session, name)?.unwrap_or_default();
    let mut since = decision.since;
    let mut events = host.events(session, since, decision.until, Some(name))?;
    let tool_closed =
        |event: &Event| matches!(event, Event::CallClosed { call, .. } if call.kind == TOOL);
    let appends_tip = |event: &Event| matches!(event, Event::NodeAppended { node, .. } if branch.tip.as_ref() == Some(&node.id));
    let looks_back = events.iter().any(tool_closed);
    while looks_back && since > 0 && !events.iter().any(appends_tip) {
        let from = since.saturating_sub(PAGE);
        let mut earlier = host.events(session, from, since, Some(name))?;
        earlier.append(&mut events);
        (events, since) = (earlier, from);
    }
    Ok((events, branch))
}
