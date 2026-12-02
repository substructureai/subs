use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde_json::json;
use substructure::Command;

use crate::{
    Actions, Config, MODEL, Message, ModelCall, Rules, Toolbox, Turn, command, read_attachment,
    user,
};

/// The default worker. Each decision runs the agent its branch names, as
/// the catalog has it now, with the branch's changes to its settings. An
/// agent with `max_inline` always offers `read_attachment`, so its tools
/// stay the same through a session.
pub struct Worker(pub Toolbox);

impl Worker {
    /// A request with a `config` body changes the settings; any other is a
    /// turn.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run)?;
        let mut config = Config::of(turn.branch.state.as_ref());
        let mut actions = Actions::new(&turn);
        let change = turn
            .request
            .as_ref()
            .and_then(|request| request.get("config"));
        if let Some(change) = change {
            match config.merge(change) {
                Ok(merged) => {
                    config = merged;
                    actions.finish(&config);
                }
                Err(reason) => actions.fail(reason),
            }
        } else if turn.request.is_some() {
            let agent = config.apply(self.0.agent(&turn.branch.worker).await?);
            let mut call = self.0.model_call(&agent).await?;
            let text = agent.default.max_inline;
            if text.is_some() {
                call.offer(read_attachment())?;
            }
            let (image, pdf) = self.0.llm(&agent.llm).await?.limits();
            let rules = Rules { image, pdf, text };
            actions = self.turn(&turn, &call, &rules).await?;
        }
        actions.state = Some(json!({ "config": config }));
        Ok(actions)
    }

    /// Appends the request, and asks the model; appends each tool result as
    /// it closes, and asks the model again once nothing is in flight; and
    /// appends the model's answer, then runs its tool calls, or finishes
    /// with it. A close of a kind none of its tools has, such as another
    /// worker's `interrupt`, is otherwise ignored.
    pub async fn turn(
        &self,
        turn: &Turn,
        call: &ModelCall,
        rules: &Rules,
    ) -> Result<Actions, String> {
        let mut actions = Actions::new(turn);
        let attach = async |message| self.0.attach(message, &|file| rules.name(file)).await;
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.started() {
            match user(request) {
                Ok(message) => {
                    actions.append(&attach(message).await?);
                    actions.ask_model(call);
                }
                Err(reason) => actions.fail(reason),
            }
            return Ok(actions);
        }
        if turn.reset {
            if !turn.in_flight() {
                actions.ask_model(call);
            }
            return Ok(actions);
        }
        let mut answered = false;
        for closed in &turn.closed {
            if closed.call.kind == MODEL {
                match closed.answer() {
                    Err(reason) => actions.fail(reason),
                    Ok(_) if closed.call.from.as_ref() != actions.tip() => continue,
                    Ok(answer) if answer.tool_calls().is_empty() => {
                        actions.append(&answer);
                        actions.finish(&answer);
                    }
                    Ok(answer) => {
                        actions.append(&answer);
                        for (id, name, arguments) in answer.tool_calls() {
                            if let Some(tool) = call.tool(name) {
                                actions.run_tool(tool, id, arguments);
                            } else {
                                let unknown = format!("no tool is named {name}");
                                actions.append(&Message::failed(id, unknown));
                                answered = true;
                            }
                        }
                    }
                }
                break;
            }
            if call.runs(&closed.call.kind) {
                actions.append(&attach(closed.tool_result()).await?);
                answered = true;
            }
        }
        if answered && !actions.in_flight() {
            actions.ask_model(call);
        }
        Ok(actions)
    }
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}
