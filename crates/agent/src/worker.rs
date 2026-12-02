use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use substructure::Command;

use crate::{
    Actions, Config, FILES, ModelCall, Rules, Settings, Toolbox, Turn, command, read_attachment,
    user,
};

/// The default worker. Each decision runs the agent its branch names, as
/// the catalog has it now, with the branch's changes to its settings. An
/// agent whose text has a limit always offers `read_attachment`, so its
/// tools stay the same through a session.
pub struct Worker(pub Toolbox);

/// The default worker's state on a branch.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// The branch's changes to its agent's settings.
    config: Config,
    /// The base64 bytes of the images and PDFs shown on the branch.
    shown: u64,
}

impl Worker {
    /// A request with a `config` body changes the settings; any other is a
    /// turn.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run)?;
        let state = turn.branch.state.clone().unwrap_or_default();
        let mut state: State = serde_json::from_value(state).unwrap_or_default();
        let mut actions = Actions::new(&turn);
        let change = turn
            .request
            .as_ref()
            .and_then(|request| request.get("config"));
        if let Some(change) = change {
            match state.config.merge(change) {
                Ok(merged) => {
                    state.config = merged;
                    actions.finish(&state.config);
                }
                Err(reason) => actions.fail(reason),
            }
        } else if turn.request.is_some() {
            let agent = state.config.apply(self.0.agent(&turn.branch.worker).await?);
            let profile = self.0.profile(&agent).await?;
            let mut rules = Rules::of(&profile, &agent, state.shown)?;
            let mut settings = self.0.settings(&agent).await?;
            if rules.text.is_some() {
                settings.offer(read_attachment())?;
            }
            let mut call = self.0.model_call(&agent, &settings).await?;
            call.cache_key = Some(run.session.clone());
            actions = self.turn(&turn, &call, &settings, &mut rules).await?;
            state.shown = rules.shown;
        }
        actions.state = Some(json!(state));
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
        rules: &mut Rules,
    ) -> Result<Actions, String> {
        let mut actions = Actions::new(turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() {
            match user(request) {
                Ok(message) => {
                    let message = self.0.attach(message, |file| rules.not_shown(file)).await?;
                    actions.append(&message);
                    actions.ask_model(call);
                }
                Err(reason) => actions.fail(reason),
            }
            return Ok(actions);
        }
        for closed in turn.closed.iter().filter(|_| !turn.reset) {
            match (closed.answer(), rules.tool_result(closed)) {
                (Some(Ok(answer)), _) => actions.follow(&answer, settings),
                (Some(Err(reason)), _) => actions.fail(reason),
                (None, Some(result)) if closed.call.kind == FILES => actions.append(&result),
                (None, Some(result)) => {
                    let result = self.0.attach(result, |file| rules.not_shown(file)).await?;
                    actions.append(&result);
                }
                (None, None) => {}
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
