use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use substructure::Command;

use crate::rules::{reads_attachment, tool_result};
use crate::{
    Actions, Config, Message, ModelCall, Profile, Rules, Toolbox, Turn, command, read_attachment,
    user,
};

/// The default worker. Each decision runs the agent its branch names, as
/// the catalog has it now, with the branch's changes to its settings, on
/// its model's profile as it was at the branch's first turn. An
/// agent whose text has a limit always offers `read_attachment`, and on a
/// branch less deep than `max_depth`, or forked from its caller's path,
/// its subagents, so its tools stay the same through a session and a
/// forked subagent's are its caller's.
pub struct Worker(pub Toolbox);

/// The default worker's state on a branch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The branch's changes to its agent's settings.
    pub config: Config,
    /// Its model's profile, read at its first turn, and again after its
    /// settings change, so its tools and limits stay the same.
    pub profile: Option<Profile>,
    /// The base64 bytes of the images and PDFs its path has shown, which a
    /// forked subagent's path holds too.
    pub shown: u64,
    /// 0 for a branch asked from outside, else one below its caller's.
    pub depth: u64,
    /// It started at a node, as a forked subagent does.
    pub forked: bool,
    /// The handles of the detached subagents it started whose answers it
    /// has not had.
    pub working: Vec<String>,
    /// Others', such as a remote worker's built on this one, kept as they
    /// are.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl Worker {
    /// A request with a `config` body changes the settings; any other is a
    /// turn. A new branch takes its depth, and what it counts as shown,
    /// from its first request, as a subagent's says.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let state = turn.branch.state.clone().unwrap_or_default();
        let mut state: State = serde_json::from_value(state).unwrap_or_default();
        if turn.branch.state.is_none() {
            let request = turn.request.as_ref();
            let shown = request.and_then(|request| request["shown"].as_u64());
            state.shown = shown.unwrap_or(0);
            state.depth = turn.depth();
            state.forked = turn.branch.tip.is_some();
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
                    state.profile = None;
                    actions.finish(&state.config);
                }
                Err(reason) => actions.fail(reason),
            }
        } else if turn.request.is_some() {
            let agent = self.0.agent(&turn.branch.worker).await?;
            let agent = state.config.apply(agent)?;
            let profile = match &state.profile {
                Some(profile) => profile.clone(),
                None => self.0.profile(&agent).await?,
            };
            let rules = Rules::of(&profile, &agent)?;
            let mut settings = self.0.settings(&agent, &profile).await?;
            state.profile = Some(profile);
            if rules.text.is_some() {
                settings.offer(read_attachment())?;
            }
            if state.depth < rules.max_depth || state.forked {
                for tool in self.0.subagents(&agent, rules.subagent_tools).await? {
                    settings.offer(tool)?;
                }
            }
            let call = self.0.model_call(&agent, &settings, &run.session).await?;
            actions = self.turn(&turn, &call, &rules, &mut state).await?;
        }
        actions.state = Some(json!(state));
        Ok(actions)
    }

    /// Appends the request and asks the model with `call`; appends each
    /// tool result as it closes, a waited subagent's answer included;
    /// follows the model's answer with the tools it was offered, starting
    /// subagents as `state` says; and asks the model again whenever the
    /// request is left idle. A request first answers the tool calls an
    /// earlier one left open, and a detached subagent's answer is its
    /// subagent's no longer working. What is shown adds to `state.shown`.
    pub async fn turn(
        &self,
        turn: &Turn,
        call: &ModelCall,
        rules: &Rules,
        state: &mut State,
    ) -> Result<Actions, String> {
        let mut actions = Actions::new(turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() {
            for id in &turn.unanswered {
                let ended = "The request ended before this call did.";
                actions.append(&Message::failed(id, ended));
            }
            let handle = &request["subagent"]["handle"];
            state.working.retain(|working| handle != working.as_str());
            match user(request) {
                Ok(message) => {
                    let shown = &mut state.shown;
                    let message = self.0.attach(message, |file| rules.not_shown(file, shown));
                    actions.append(&message.await?);
                    actions.ask_model(call);
                }
                Err(reason) => actions.fail(reason),
            }
        }
        for closed in &turn.closed {
            match (closed.answer(), tool_result(closed)) {
                (Some(Ok(answer)), _) => {
                    let offered = self.0.offered(closed).await?;
                    actions.follow(&answer, &offered, state, rules.max_depth)
                }
                (Some(Err(reason)), _) => actions.fail(reason),
                (None, Some(result)) if reads_attachment(closed) => actions.append(&result),
                (None, Some(result)) => {
                    let shown = &mut state.shown;
                    let result = self.0.attach(result, |file| rules.not_shown(file, shown));
                    actions.append(&result.await?);
                }
                (None, None) => {}
            }
        }
        for result in actions.answer_waits(&turn.queued, state) {
            let shown = &mut state.shown;
            let result = self.0.attach(result, |file| rules.not_shown(file, shown));
            actions.append(&result.await?);
        }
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
