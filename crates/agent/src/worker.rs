use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde_json::json;
use substructure::Command;

use crate::{
    Actions, Config, File, ModelCall, Rules, Settings, Toolbox, Turn, command, read_attachment,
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
            let rules = Rules::of(&self.0.llm(&agent.llm).await?, &agent)?;
            let mut settings = self.0.settings(&agent).await?;
            if rules.text.is_some() {
                settings.offer(read_attachment())?;
            }
            let mut call = self.0.model_call(&agent, &settings).await?;
            call.cache_key = Some(run.session.clone());
            actions = self.turn(&turn, &call, &settings, &rules).await?;
        }
        actions.state = Some(json!({ "config": config }));
        Ok(actions)
    }

    /// Appends the request and asks the model; appends each tool result as
    /// it closes; follows the model's answer; and asks the model again
    /// whenever the request is left idle, such as after the last tool
    /// result, or another worker's `interrupt`, or a reset.
    pub async fn turn(
        &self,
        turn: &Turn,
        call: &ModelCall,
        settings: &Settings,
        rules: &Rules,
    ) -> Result<Actions, String> {
        let mut actions = Actions::new(turn);
        let attach = async |message, whole: bool| {
            let not_shown = |file: &File| rules.not_shown(file).filter(|_| !whole);
            self.0.attach(message, &not_shown).await
        };
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() {
            match user(request) {
                Ok(message) => {
                    actions.append(&attach(message, false).await?);
                    actions.ask_model(call);
                }
                Err(reason) => actions.fail(reason),
            }
            return Ok(actions);
        }
        for closed in turn.closed.iter().filter(|_| !turn.reset) {
            match closed.answer() {
                Some(Ok(answer)) => actions.follow(&answer, settings),
                Some(Err(reason)) => actions.fail(reason),
                None => {
                    if let Some(result) = rules.tool_result(closed) {
                        let whole = rules.shows_whole(closed);
                        actions.append(&attach(result, whole).await?);
                    }
                }
            }
        }
        if (turn.reset || !turn.closed.is_empty()) && actions.idle() {
            actions.ask_model(call);
        }
        rules.clamp(&mut actions.list);
        Ok(actions)
    }
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}
