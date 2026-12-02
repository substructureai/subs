use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use substructure::Command;

use crate::{
    Actions, Config, FILES, Message, ModelCall, Rules, Toolbox, Turn, command, read_attachment,
    user,
};

/// The default worker. Each decision runs the agent its branch names, as
/// the catalog has it now, with the branch's changes to its settings. An
/// agent whose text has a limit always offers `read_attachment`, and on a
/// branch less deep than `max_depth` its subagents, so its tools stay the
/// same through a session.
pub struct Worker(pub Toolbox);

/// The default worker's state on a branch.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// The branch's changes to its agent's settings.
    config: Config,
    /// The base64 bytes of the images and PDFs shown on the branch.
    shown: u64,
    /// Others', such as a remote worker's built on this one, kept as they
    /// are.
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Worker {
    /// A request with a `config` body changes the settings; any other is a
    /// turn. A new branch counts as shown what its request says, as a forked
    /// subagent's does.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run)?;
        let state = turn.branch.state.clone().unwrap_or_default();
        let mut state: State = serde_json::from_value(state).unwrap_or_default();
        if turn.branch.state.is_none() {
            let request = turn.request.as_ref();
            let shown = request.and_then(|request| request["shown"].as_u64());
            state.shown = shown.unwrap_or(0);
        }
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
            let agent = self.0.agent(&turn.branch.worker).await?;
            let agent = state.config.apply(agent)?;
            let profile = self.0.profile(&agent).await?;
            let mut rules = Rules::of(&profile, &agent, state.shown)?;
            let mut settings = self.0.settings(&agent).await?;
            if rules.text.is_some() {
                settings.offer(read_attachment())?;
            }
            if turn.depth() < rules.max_depth {
                for tool in self.0.subagents(&agent, rules.subagent_tools).await? {
                    settings.offer(tool)?;
                }
            }
            let session = Some(run.session.clone());
            let call = self.0.model_call(&agent, &settings, session).await?;
            actions = self.turn(&turn, &call, &mut rules).await?;
            state.shown = rules.shown;
        }
        actions.state = Some(json!(state));
        Ok(actions)
    }

    /// Appends the request and asks the model with `call`; appends each
    /// tool result as it closes; follows the model's answer with the tools
    /// it was offered; and asks the model again whenever the request is
    /// left idle.
    pub async fn turn(
        &self,
        turn: &Turn,
        call: &ModelCall,
        rules: &mut Rules,
    ) -> Result<Actions, String> {
        let mut actions = Actions::new(turn);
        actions.shown = rules.shown;
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() {
            for id in &turn.unanswered {
                let ended = "The request ended before this call did.";
                actions.append(&Message::failed(id, ended));
            }
            match user(request) {
                Ok(message) => {
                    let message = self.0.attach(message, |file| rules.not_shown(file)).await?;
                    actions.append(&rules.name_pdfs(message));
                    actions.ask_model(call);
                }
                Err(reason) => actions.fail(reason),
            }
        }
        for closed in &turn.closed {
            match (closed.answer(), rules.tool_result(closed)) {
                (Some(Ok(answer)), _) => actions.follow(&answer, &self.0.offered(closed).await?),
                (Some(Err(reason)), _) => actions.fail(reason),
                (None, Some(result)) if closed.call.kind == FILES => actions.append(&result),
                (None, Some(result)) => {
                    let result = self.0.attach(result, |file| rules.not_shown(file)).await?;
                    actions.append(&rules.name_pdfs(result));
                }
                (None, None) => {}
            }
        }
        actions.answer_waits(&turn.queued);
        actions.ask_if_idle(call);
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
