use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::Command;

use crate::error::say;
use crate::rules::{reads_attachment, tool_result};
use crate::{
    Actions, CLIENT, Config, Message, ModelCall, Role, SUMMARISE, Tool, Toolbox, Turn, command,
    compacted, fold, path, summarise, summarises, user,
};

/// What the summary of a path cut short by an overflow says of the rest.
const LEFT_OUT: &str = "It leaves out the last steps, which made the conversation too long \
    for the model.";

/// The default worker. Each decision runs with the config of its branch's
/// path. A path with none, a new session's or a fresh subagent's, starts
/// with its branch's agent's, read with an `agent` call; a forked one has
/// its caller's. Nothing else reads an agent but a `config` request that
/// names one, or a model, so a catalog edit or an MCP server's new tools
/// reach a path only when asked. It keeps no branch state: all it decides
/// from is on the path.
pub struct Worker(pub Toolbox);

impl Worker {
    /// A request with a `config` body changes the path's config, one with
    /// a `compact` body asks for a summary, and any other is a turn.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        if let Some(request) = &turn.request {
            if summarises(request) {
                actions = summarise(&turn);
            } else if let Some(change) = request.get("config") {
                if let Err(reason) = self.change(run, &turn, &mut actions, change).await {
                    actions.fail(reason);
                }
            } else if let Some(config) = self.config(run, &turn, &mut actions).await? {
                self.turn(run, &turn, &mut actions, &config).await?
            }
        }
        Ok(actions)
    }

    /// The config of the turn's path; with none, its branch's agent's at
    /// the request's `depth`, or 0, read with an `agent` call and appended
    /// whole. A request whose `depth` the path's config does not have, a
    /// forked subagent's, appends it as an update. None while it is read.
    pub async fn config(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
    ) -> Result<Option<Config>, String> {
        let depth = turn.request.as_ref().and_then(|r| r["depth"].as_u64());
        if let Some(mut config) = fold(run, turn.branch.tip.as_ref()).await? {
            if let Some(depth) = depth.filter(|depth| *depth != config.depth) {
                actions.config(json!({ "depth": depth }), false)?;
                config.depth = depth;
            }
            return Ok(Some(config));
        }
        let read = json!({"agent": turn.branch.worker, "depth": depth.unwrap_or(0)});
        let Some(config) = self.0.read_agent(turn, actions, read)? else {
            return Ok(None);
        };
        actions.config(&config, true)?;
        Ok(Some(config))
    }

    /// Proposes what the `config` request `change` asks, and finishes it.
    /// An agent it names is read at the path's depth with an `agent` call, and
    /// appended whole, as is the branch's agent's on a path with no config;
    /// the rest is an update of the path's config. An `llm` or `model` is
    /// read for the path's agent, and the update takes the `limits` and
    /// `max_tokens` read with them, unless it asks `max_tokens`. Its `tools`
    /// and `deferred` are a client's, and replace the client's in each.
    /// Refused, with nothing appended, if it is not an object, asks
    /// `limits`, or a tool that is not a client's, or merged is not a
    /// config, or asks more `max_tokens` than the model writes.
    pub async fn change(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
        change: &Value,
    ) -> Result<(), String> {
        let mut update = change.as_object().cloned().ok_or("a config is an object")?;
        let named = match update.remove("agent") {
            Some(Value::String(name)) => Some(name),
            Some(_) => return Err("agent is an agent's name".into()),
            None => None,
        };
        if update.contains_key("limits") {
            return Err("limits are the model's, read with it".into());
        }
        let path = fold(run, turn.branch.tip.as_ref()).await?;
        let depth = path.as_ref().map_or(0, |path| path.depth);
        let name = named.as_deref().unwrap_or(&turn.branch.worker);
        let mut read = json!({"agent": name, "depth": depth});
        for key in ["llm", "model"] {
            match update.get(key) {
                Some(Value::String(asked)) => read[key] = json!(asked),
                Some(_) => return Err(format!("{key} is a name")),
                None => {}
            }
        }
        let asked = |key: &str| match update.get(key) {
            Some(tools) => Vec::<Tool>::deserialize(tools).map(Some).map_err(say),
            None => Ok(None),
        };
        let (tools, deferred) = (asked("tools")?, asked("deferred")?);
        let theirs = |tool: &&Tool| tool.kind == CLIENT && tool.server.is_none();
        if let Some(tool) = tools.iter().chain(&deferred).flatten().find(|t| !theirs(t)) {
            return Err(format!("tool {} is not a client's", tool.name));
        }
        let switch = update.contains_key("llm") || update.contains_key("model");
        let (full, base) = match path {
            Some(path) if named.is_none() && !switch => (false, path),
            path => {
                let Some(config) = self.0.read_agent(turn, actions, read)? else {
                    return Ok(());
                };
                match path {
                    Some(path) if named.is_none() => {
                        let read = serde_json::to_value(&config).map_err(say)?;
                        for key in ["llm", "model", "limits", "max_tokens"] {
                            if key != "max_tokens" || !update.contains_key(key) {
                                update.insert(key.into(), read[key].clone());
                            }
                        }
                        (false, path)
                    }
                    _ => {
                        update.remove("llm");
                        update.remove("model");
                        (true, config)
                    }
                }
            }
        };
        let offered = clients(base.clone(), tools, deferred)?;
        for (key, offered) in [("tools", offered.tools), ("deferred", offered.deferred)] {
            if update.contains_key(key) {
                update.insert(key.into(), serde_json::to_value(offered).map_err(say)?);
            }
        }
        let changed = base.merge(&Value::Object(update.clone()))?;
        if let (Some(asked), Some(most)) = (changed.max_tokens, changed.limits.max_output)
            && asked > most
        {
            let model = &changed.model;
            return Err(format!("{model} writes at most {most} tokens, not {asked}"));
        }
        if full {
            actions.config(&base, true)?;
        }
        if !update.is_empty() {
            actions.config(&update, false)?;
        }
        actions.finish(update)
    }

    /// Appends the request and asks the model; appends each tool result
    /// as it closes, a blocking subagent's answer included; follows the
    /// model's answer, with its `tokens`, with the tools of `config`, the
    /// path's; appends background subagents' answers, attached, once idle;
    /// and whenever the request is left idle, waits for a background
    /// subagent if the path ends with an answer, or else finishes with an
    /// answer that has no tool calls, or else asks the model again. A
    /// request first answers the tool calls an earlier one left open.
    ///
    /// It compacts the branch instead of asking the model when
    /// [`Config::compacts`] says so of the path, and when a call fails as
    /// too long, or else the request fails. Then it starts the branch
    /// again from `config`, whole, the summary, the path's files, named,
    /// and the path's last message if it is a user's.
    pub async fn turn(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
        config: &Config,
    ) -> Result<(), String> {
        let Some(request) = &turn.request else {
            return Ok(());
        };
        let call = &ModelCall {
            cache_key: Some(run.session.clone()),
        };
        let attach = |message| self.0.attach(message, |file| config.not_shown(file));
        if !turn.model_asked() && !turn.compacted() {
            for id in &turn.unanswered {
                let ended = "The request ended before this call did.";
                actions.append(&Message::failed(id, ended))?;
            }
            match user(request) {
                Ok(message) => actions.append(&attach(message).await?)?,
                Err(reason) => actions.fail(reason),
            }
        }
        let agent = &turn.branch.worker;
        for closed in &turn.closed {
            match (closed.answer(), closed.summary(), tool_result(closed)) {
                (Some(Ok(answer)), ..) => self.0.follow(actions, &answer, config).await?,
                (Some(Err(reason)), ..) if closed.overflowed() => {
                    let nodes = actions.nodes(run).await?;
                    match config.compacts(&nodes, true) {
                        Some(at) => actions.compact(agent, call, SUMMARISE, Some(at))?,
                        None => actions.fail(reason),
                    }
                }
                (Some(Err(reason)), ..) | (_, Some(Err(reason)), _) => actions.fail(reason),
                (_, Some(Ok(summary)), _) => {
                    let mut summary = format!("The conversation so far, in summary:\n\n{summary}");
                    if closed.call.from != turn.branch.tip {
                        summary = format!("{summary}\n\n{LEFT_OUT}");
                    }
                    let path = path(run, turn.branch.tip.as_ref()).await?;
                    let (summary, last) = compacted(Message::user(summary), &path);
                    let summary = self.0.attach(summary, |file| Some(config.name(file)));
                    actions.reset(None);
                    actions.config(config, true)?;
                    actions.append(&summary.await?)?;
                    if let Some(last) = last {
                        actions.append(&last)?;
                    }
                }
                (_, _, Some(result)) if reads_attachment(closed) => actions.append(&result)?,
                (_, _, Some(result)) => actions.append(&attach(result).await?)?,
                _ => {}
            }
        }
        if actions.idle() {
            for closed in &turn.pending {
                actions.append(&attach(closed.heard()).await?)?;
            }
            let nodes = actions.nodes(run).await?;
            let answer = nodes
                .last()
                .and_then(|tip| Message::deserialize(&tip.body).ok());
            let answer = answer.filter(|answer| answer.role == Role::Assistant);
            match (answer, config.compacts(&nodes, false)) {
                (Some(_), _) if actions.waits() => {}
                (Some(answer), _) if answer.tool_calls().is_empty() => actions.finish(answer)?,
                (_, Some(at)) => actions.compact(agent, call, SUMMARISE, Some(at))?,
                _ => actions.ask_model(call)?,
            }
        }
        config.clamp(&mut actions.list);
        Ok(())
    }
}

/// `config` with its client tools replaced by `tools`, if given, and its
/// deferred ones by `deferred`. Refused if two tools have one name.
fn clients(
    mut config: Config,
    tools: Option<Vec<Tool>>,
    deferred: Option<Vec<Tool>>,
) -> Result<Config, String> {
    let theirs = |tool: &Tool| tool.kind == CLIENT;
    if tools.is_some() {
        config.tools.retain(|tool| !theirs(tool));
    }
    if deferred.is_some() {
        config.deferred.retain(|tool| !theirs(tool));
    }
    for (asked, defer) in [(tools, false), (deferred, true)] {
        for tool in asked.into_iter().flatten() {
            config.offer(tool, defer)?;
        }
    }
    config.tools.sort_by(|a, b| a.name.cmp(&b.name));
    config.deferred.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(config)
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}
