use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use substructure::Command;

use crate::{
    Actions, Config, FILES, Lineage, Message, ModelCall, Rules, Toolbox, Turn, command,
    read_attachment, user,
};

/// The default worker. Each decision runs the agent its branch names, as
/// the catalog has it now, with the branch's changes to its settings. An
/// agent whose text has a limit always offers `read_attachment`, and on a
/// branch less deep than `max_depth`, or forked from its caller's path,
/// its subagents, so its tools stay the same through a session and a
/// forked subagent's are its caller's.
pub struct Worker(pub Toolbox);

/// The default worker's state on a branch.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// The branch's changes to its agent's settings.
    config: Config,
    /// The base64 bytes of the images and PDFs shown on the branch.
    shown: u64,
    /// Its depth, from its first request.
    depth: u64,
    /// It started at a node, as a forked subagent does.
    forked: bool,
    /// The handles of the detached subagents it started whose answers it
    /// has not had.
    working: Vec<String>,
    /// Others', such as a remote worker's built on this one, kept as they
    /// are.
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Worker {
    /// A request with a `config` body changes the settings; any other is a
    /// turn. A new branch takes its depth, and what it counts as shown,
    /// from its first request, as a subagent's says.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run)?;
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
            if state.depth < rules.max_depth || state.forked {
                for tool in self.0.subagents(&agent, rules.subagent_tools).await? {
                    settings.offer(tool)?;
                }
            }
            let session = Some(run.session.clone());
            let call = self.0.model_call(&agent, &settings, session).await?;
            let mut lineage = Lineage {
                depth: state.depth,
                max_depth: rules.max_depth,
                shown: state.shown,
                working: state.working.clone(),
            };
            actions = self.turn(&turn, &call, &mut rules, &mut lineage).await?;
            state.shown = rules.shown;
            state.working = lineage.working;
        }
        actions.state = Some(json!(state));
        Ok(actions)
    }

    /// Appends the request and asks the model with `call`; appends each
    /// tool result as it closes, a waited subagent's answer included;
    /// follows the model's answer with the tools it was offered, starting
    /// subagents as `lineage` says; and asks the model again whenever the
    /// request is left idle. A request first answers the tool calls an
    /// earlier one left open, and a detached subagent's answer is its
    /// subagent's no longer working.
    pub async fn turn(
        &self,
        turn: &Turn,
        call: &ModelCall,
        rules: &mut Rules,
        lineage: &mut Lineage,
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
            lineage.working.retain(|working| handle != working.as_str());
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
                (Some(Ok(answer)), _) => {
                    let offered = self.0.offered(closed).await?;
                    actions.follow(&answer, &offered, lineage)
                }
                (Some(Err(reason)), _) => actions.fail(reason),
                (None, Some(result)) if closed.call.kind == FILES => actions.append(&result),
                (None, Some(result)) => {
                    let result = self.0.attach(result, |file| rules.not_shown(file)).await?;
                    actions.append(&rules.name_pdfs(result));
                }
                (None, None) => {}
            }
        }
        for result in actions.answer_waits(&turn.queued, lineage) {
            let result = self.0.attach(result, |file| rules.not_shown(file)).await?;
            actions.append(&rules.name_pdfs(result));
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
