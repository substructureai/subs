use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use substructure::{Command, NodeId};

use crate::rules::{reads_attachment, tool_result};
use crate::{
    Actions, Agent, CALL_TOOL, CLIENT, Config, Message, ModelCall, Rules, SUMMARISE, Settings,
    TOOL_SEARCH, Tool, Toolbox, Turn, command, compacted, path, read_attachment, summarise,
    summarises, user,
};

/// What the summary of a path cut short by an overflow says of the rest.
const LEFT_OUT: &str = "It leaves out the last steps, which made the conversation too long \
    for the model.";

/// The default worker. Each decision runs the agent its branch names, as
/// the catalog has it now, with the branch's changes to its settings. Its
/// model calls are made with the rules and settings of the branch's first
/// call on its model, or its caller's for a forked subagent of the same
/// agent, read again only when its llm or model changes, or after it is
/// compacted. So a catalog edit or an MCP server's new tools reach new
/// branches only. An agent whose text has a limit offers
/// `read_attachment`, and on a branch less deep than `max_depth`, or forked
/// from its caller's path, its subagents. A branch's client's tools join
/// them, and stay through a compaction. If its agent defers, its MCP and
/// client's tools are not sent: `tool_search` finds them, and `call_tool`
/// calls them.
pub struct Worker(pub Toolbox);

/// The default worker's state on a branch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The branch's changes to its agent's settings.
    pub config: Config,
    /// Its rules, with its model's limits, read with `settings`.
    pub rules: Option<Rules>,
    /// The hash of the settings of its model calls, so its system text and
    /// tools stay the same.
    pub settings: Option<String>,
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
    /// The tokens its last model call used, input, cache and output; 0
    /// once it is compacted.
    pub used: u64,
    /// The node its last answered model call was made from, whose path is
    /// known to fit the model's context; none once it is compacted.
    pub fits: Option<NodeId>,
    /// Since it was last compacted, the tokens its first model call used,
    /// or 0 before that call; none if it never was.
    pub compacted: Option<u64>,
    /// Others', such as a remote worker's built on this one, kept as they
    /// are.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl Worker {
    /// A request with a `config` body changes the settings, one with a
    /// `compact` body asks for a summary, and any other is a turn. A new
    /// branch takes its depth, what it counts as shown, and its caller's
    /// rules and settings from its first request, as a subagent's says.
    /// Refused if the branch's state can't be read.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut state = match &turn.branch.state {
            Some(kept) => State::deserialize(kept)
                .map_err(|error| format!("the branch's state can't be read: {error}"))?,
            None => {
                let request = turn.request.as_ref().unwrap_or(&Value::Null);
                State {
                    shown: request["shown"].as_u64().unwrap_or(0),
                    rules: Rules::deserialize(&request["rules"]).ok(),
                    settings: request["settings"].as_str().map(str::to_owned),
                    depth: turn.depth(),
                    forked: turn.branch.tip.is_some(),
                    ..State::default()
                }
            }
        };
        let mut actions = Actions::new(&turn);
        let change = turn
            .request
            .as_ref()
            .and_then(|request| request.get("config"));
        if let Some(change) = change {
            match self
                .configure(&turn.branch.worker, &mut state, change)
                .await
            {
                Ok(()) => actions.finish(&state.config),
                Err(reason) => actions.fail(reason),
            }
        } else if turn.request.as_ref().is_some_and(summarises) {
            actions = summarise(&turn);
        } else if turn.request.is_some() {
            let agent = self.0.agent(&turn.branch.worker).await?;
            let agent = state.config.apply(agent)?;
            if turn
                .closed
                .iter()
                .any(|closed| matches!(closed.summary(), Some(Ok(_))))
            {
                state.rules = None;
            }
            let (call, rules) = self.model_call(&agent, &mut state, &run.session).await?;
            actions = self.turn(run, &turn, &call, &rules, &mut state).await?;
        }
        actions.state = Some(json!(state));
        Ok(actions)
    }

    /// Merges `change` into the branch's config. The settings `state`
    /// keeps take the system text and effort `change` names, as `agent`
    /// has them with it, and the client's tools it names, deferred if the
    /// agent defers, and keep the rest. An llm or model it names makes
    /// them again at the next model call.
    pub async fn configure(
        &self,
        agent: &str,
        state: &mut State,
        change: &Value,
    ) -> Result<(), String> {
        let config = state.config.merge(change)?;
        if let Some(kept) = &state.settings {
            let agent = config.apply(self.0.agent(agent).await?)?;
            let mut settings = self.0.load(kept).await?;
            if change.get("system").is_some() {
                settings.system = agent.system;
            }
            if change.get("effort").is_some() {
                settings.effort = agent.effort;
            }
            if change.get("tools").is_some() {
                let made = [CLIENT, TOOL_SEARCH, CALL_TOOL];
                settings.tools.retain(|tool| !made.contains(&&*tool.kind));
                offer(&mut settings, config.tools()?, agent.defer)?;
            }
            state.settings = Some(self.0.store(&settings).await?);
        }
        state.config = config;
        Ok(())
    }

    /// The call of `agent`'s model on the branch, and its rules: those and
    /// the settings `state` keeps, if they are of its llm and model, or
    /// else made now from the catalog with the branch's client's tools,
    /// those of the settings it kept, or else of its config, which `state`
    /// then keeps. Rules of its llm and model kept without settings, as a
    /// forked subagent's caller's, give their limits.
    pub async fn model_call(
        &self,
        agent: &Agent,
        state: &mut State,
        cache_key: &str,
    ) -> Result<(ModelCall, Rules), String> {
        let model = (&agent.llm, &agent.model);
        let kept = state.rules.take();
        let kept = kept.filter(|kept| (&kept.limits.llm, &kept.limits.model) == model);
        let (rules, settings) = match (kept, state.settings.take()) {
            (Some(rules), Some(settings)) => (rules, settings),
            (kept, settings) => {
                let client = match settings {
                    Some(kept) => self.0.load(&kept).await?.tools,
                    None => state.config.tools()?,
                };
                let limits = match kept {
                    Some(rules) => rules.limits,
                    None => self.0.limits(agent).await?,
                };
                let rules = Rules::of(&limits, agent)?;
                let mut settings = self.0.settings(agent, &limits).await?;
                let mut tools: Vec<Tool> =
                    client.into_iter().filter(|t| t.kind == CLIENT).collect();
                tools.extend(rules.text.map(|_| read_attachment()));
                if state.depth < rules.max_depth || state.forked {
                    tools.extend(self.0.subagents(agent, rules.subagent_tools).await?);
                }
                offer(&mut settings, tools, agent.defer)?;
                (rules, self.0.store(&settings).await?)
            }
        };
        let call = ModelCall {
            llm: agent.llm.clone(),
            model: agent.model.clone(),
            settings: settings.clone(),
            cache_key: Some(cache_key.to_owned()),
        };
        state.rules = Some(rules.clone());
        state.settings = Some(settings);
        Ok((call, rules))
    }

    /// Appends the request and asks the model with `call`; appends each
    /// tool result as it closes, a waited subagent's answer included;
    /// follows the model's answer with the tools it was offered, starting
    /// subagents as `state` says; and asks the model again whenever the
    /// request is left idle. A request first answers the tool calls an
    /// earlier one left open, and a detached subagent's answer is its
    /// subagent's no longer working. What is shown adds to `state.shown`.
    ///
    /// It compacts the branch instead of asking the model when
    /// [`Rules::compacts`] says so after the last call, and when a call
    /// fails as too long: it asks for a summary of the path to the tip, or
    /// after an overflow to the node the last answered call was made from,
    /// whose request fit; with none since the last compaction, the request
    /// fails. Then it starts the branch again from the summary, the path's
    /// files, named, and the request's message if the path ends with it.
    pub async fn turn(
        &self,
        run: &Run,
        turn: &Turn,
        call: &ModelCall,
        rules: &Rules,
        state: &mut State,
    ) -> Result<Actions, String> {
        let mut actions = Actions::new(turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() && !turn.compacted() {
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
                }
                Err(reason) => actions.fail(reason),
            }
        }
        let agent = &turn.branch.worker;
        for closed in &turn.closed {
            if let Some(usage) = closed.usage() {
                state.used = usage.total();
                state.fits = closed.call.from.clone();
                if state.compacted == Some(0) {
                    state.compacted = Some(state.used);
                }
            }
            match (closed.answer(), closed.summary(), tool_result(closed)) {
                (Some(Ok(answer)), ..) => {
                    let offered = self.0.offered(closed).await?;
                    for found in actions.follow(&answer, &offered, state, rules.max_depth) {
                        let shown = &mut state.shown;
                        let found = self.0.attach(found, |file| rules.not_shown(file, shown));
                        actions.append(&found.await?);
                    }
                }
                (Some(Err(reason)), ..) if closed.overflowed() => match state.fits.clone() {
                    Some(fits) => actions.compact(agent, call, SUMMARISE, Some(fits)),
                    None => actions.fail(reason),
                },
                (Some(Err(reason)), ..) | (_, Some(Err(reason)), _) => actions.fail(reason),
                (_, Some(Ok(summary)), _) => {
                    let mut summary = format!("The conversation so far, in summary:\n\n{summary}");
                    if closed.call.from != turn.branch.tip {
                        summary = format!("{summary}\n\n{LEFT_OUT}");
                    }
                    let path = path(run, turn.branch.tip.as_ref()).await?;
                    let (summary, last) = compacted(Message::user(summary), &path);
                    let summary = self.0.attach(summary, |file| Some(rules.name(file)));
                    actions.reset(None);
                    actions.append(&summary.await?);
                    state.shown = 0;
                    state.used = 0;
                    state.fits = None;
                    state.compacted = Some(0);
                    // A path that ends with a user's message ends with the
                    // request's, attached again on the new root.
                    if last.is_some() {
                        let shown = &mut state.shown;
                        let message = self
                            .0
                            .attach(user(request)?, |file| rules.not_shown(file, shown));
                        actions.append(&message.await?);
                    }
                }
                (_, _, Some(result)) if reads_attachment(closed) => actions.append(&result),
                (_, _, Some(result)) => {
                    let shown = &mut state.shown;
                    let result = self.0.attach(result, |file| rules.not_shown(file, shown));
                    actions.append(&result.await?);
                }
                _ => {}
            }
        }
        for result in actions.answer_waits(&turn.queued, state) {
            let shown = &mut state.shown;
            let result = self.0.attach(result, |file| rules.not_shown(file, shown));
            actions.append(&result.await?);
        }
        if actions.idle() && rules.compacts(state.used, state.compacted) {
            actions.compact(agent, call, SUMMARISE, actions.tip());
        }
        actions.ask_if_idle(call);
        rules.clamp(&mut actions.list);
        Ok(actions)
    }
}

/// Offers `tools`, defers MCP and client's tools as `defer` says, and
/// offers the search tools if any is deferred.
fn offer(settings: &mut Settings, tools: Vec<Tool>, defer: bool) -> Result<(), String> {
    for tool in tools {
        settings.offer(tool)?;
    }
    settings.defer(defer);
    settings.offer_search()
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}
