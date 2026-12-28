use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use substructure::{BRANCH, Command, Outcome};
use substructure_host::{Executor, Run};

use crate::error::say;
use crate::files::{self, FILES};
use crate::mcp::mcp_tools;
use crate::session;
use crate::{
    Actions, CLIENT, Closed, Config, MCP, Message, ModelCall, Reach, Role, SUMMARISE, TOOLS_LIST,
    Tool, Toolbox, Turn, call_tool, command, compacted, fold, over_limit, path, prompts,
    subagent_tool, tool_search, unanswered, user,
};

/// Why a request on a path with no config fails.
const NO_CONFIG: &str = "a path with no config starts with an agent or a config";

/// The fields of a config its tools are made from. A request whose
/// `config` names one lists its servers again.
const TOOLED: [&str; 10] = [
    "tools",
    "deferred",
    "mcp",
    "toolsets",
    "defer",
    "limits",
    "subagents",
    "max_depth",
    "volumes",
    "send_files",
];

/// The default worker. Each decision runs with the config of its branch's
/// path. A request with a `config`, as its entry made it, appends it as a
/// patch; if it names a field the tools are made from, first it lists the
/// tools of each of the config's MCP servers with `mcp` calls, all at
/// once, and then also appends an update of `tools`, `deferred` and
/// `servers` from them. Then it is a turn if it has a message, and
/// otherwise finishes with the patch. A request whose `depth` the path's
/// config has not, a subagent's, appends it. Nothing else changes a path's
/// config, so a catalog edit or an MCP server's new tools reach a path only
/// when asked. It keeps no branch state: all it decides from is on the
/// path.
pub struct Worker(pub Toolbox);

impl Worker {
    /// A request runs with its config, as [`Worker::config`] has it, as a
    /// turn, or if it has no message, finishes with its config. Refused if
    /// the config is.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        let message = match user(request) {
            Ok(message) => message,
            Err(reason) => {
                actions.fail(reason);
                return Ok(actions);
            }
        };
        match self.config(run, &turn, &mut actions).await? {
            Some(config) if message.is_some() => {
                self.turn(run, &turn, &mut actions, &config).await?
            }
            Some(_) => actions.finish(&request["config"])?,
            None => {}
        }
        Ok(actions)
    }

    /// The config the turn's request runs with: the path's, or before its
    /// model is first asked, the path's with the request's `config` and
    /// `depth` over it, appended as a patch. A request whose `config` names
    /// a field the tools are made from, or whose path has the tools of a
    /// server that needs a sign-in exactly when the owner can't use it,
    /// first lists each of its MCP servers' tools that the owner's
    /// connections say it can use, and is none until every list has
    /// closed; then it appends the patch and the update the lists make, at
    /// once. A server whose list failed is left out, as is one that needs
    /// a sign-in.
    ///
    /// Refused, with nothing appended, if the path has no config and the
    /// request gives none, or the patch makes no config, or a tool it
    /// gives is not a client's, or it fails [`Config::check`], or two
    /// tools have one name.
    pub async fn config(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
    ) -> Result<Option<Config>, String> {
        let path = fold(&turn.nodes)?;
        let Some(request) = turn.request.as_ref() else {
            return Ok(path);
        };
        if turn.model_asked() || turn.compacted() {
            return path.ok_or(NO_CONFIG.into()).map(Some);
        }
        let mut patch = match request.get("config") {
            Some(Value::Object(patch)) => patch.clone(),
            Some(_) => return Err("a config is an object".into()),
            None => Map::new(),
        };
        let theirs = |tool: &Tool| tool.kind == CLIENT && tool.server.is_none();
        for key in ["tools", "deferred"] {
            let tools = patch.get(key).map(Vec::<Tool>::deserialize).transpose();
            if let Some(tool) = tools.map_err(say)?.iter().flatten().find(|t| !theirs(t)) {
                return Err(format!("tool {} is not a client's", tool.name));
            }
        }
        let patched = |patch: &Map<String, Value>| match &path {
            Some(path) => path.patch(&Value::Object(patch.clone())),
            None if patch.is_empty() => Err(NO_CONFIG.into()),
            None => Config::from_patch(&Value::Object(patch.clone())),
        };
        let mut config = patched(&patch)?;
        let depth = request["depth"].as_u64();
        if let Some(depth) = depth.filter(|depth| *depth != config.depth) {
            patch.insert("depth".into(), json!(depth));
            config = patched(&patch)?;
        }
        config.check()?;
        let given = request.get("config").and_then(Value::as_object);
        let tooled = given.is_some_and(|given| TOOLED.iter().any(|key| given.contains_key(*key)));
        let calls = turn.calls().iter();
        let made = calls.filter(|(call, body)| lists_tools(&call.kind, body));
        let made = made.count();
        let listed = turn.finished.iter();
        let listed = listed.filter(|closed| lists_tools(&closed.call.kind, &closed.body));
        let listed: Vec<&Closed> = listed.collect();
        let reach = self.0.reach(run, &config).await?;
        let mut servers: Vec<&String> = reach.servers.keys().collect();
        let mut listing = tooled || made > 0;
        if made == 0 && !servers.is_empty() {
            let connections = self.0.connections(run).await?;
            let offers = |server: &str| {
                let tools = config.tools.iter().chain(&config.deferred);
                tools
                    .into_iter()
                    .any(|tool| tool.server.as_deref() == Some(server))
            };
            let changed = |server: &&String| {
                connections.get(*server).is_some_and(|connection| {
                    connection["auth"] == "oauth" && usable(connection) != offers(server)
                })
            };
            listing |= servers.iter().any(changed);
            servers.retain(|server| connections.get(*server).is_some_and(usable));
            if listing {
                for server in &servers {
                    actions.call(MCP, json!({"server": server, "method": TOOLS_LIST}));
                }
                if !servers.is_empty() {
                    return Ok(None);
                }
            }
        }
        if listed.len() < made {
            return Ok(None);
        }
        let update = match listing {
            true => {
                let volumes = self.0.volumes(run, &config).await?;
                Some(update(&config, &reach, &listed, &volumes)?)
            }
            false => None,
        };
        if !patch.is_empty() {
            actions.config(&patch)?;
        }
        if let Some((update, updated)) = update {
            actions.config(&update)?;
            config = updated;
        }
        Ok(Some(config))
    }

    /// Appends the request and asks the model; appends each tool result
    /// as it closes, a blocking subagent's answer included; follows the
    /// model's answer, with its `tokens`, with the tools of `config`, the
    /// path's; appends background subagents' answers, attached, once idle;
    /// and whenever the request is left idle, waits for a background
    /// subagent if the path ends with an answer, or else finishes with an
    /// answer that has no tool calls, or else asks the model again. A
    /// request first answers the tool calls an earlier one left open. A
    /// message with files to save waits for them, as [`Toolbox::settle`]
    /// says, and until the request's own is ready nothing is appended.
    ///
    /// It compacts the branch instead of asking the model when
    /// [`Config::compacts`] says so of the path, and when a call fails as
    /// too long, or else the request fails. Then it starts the branch
    /// again from `config`, whole, and what [`compacted`] keeps.
    ///
    /// The last of the config's `max_model_calls` may call no tool, and
    /// says so to the model.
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
            no_tools: false,
        };
        let toolbox = &self.0;
        if !turn.model_asked() && !turn.compacted() {
            let mut saving = Actions::new(turn);
            let message = match user(request) {
                Ok(Some(message)) => {
                    let key = (&*turn.id().0, "attachment");
                    let settled = toolbox.settle(run, turn, &mut saving, config, message, key);
                    let Some(message) = settled.await? else {
                        *actions = saving;
                        return Ok(());
                    };
                    Some(message)
                }
                Ok(None) => None,
                Err(reason) => {
                    actions.fail(reason);
                    None
                }
            };
            for id in &turn.unanswered {
                actions.append(&Message::failed(id, prompts::REQUEST_ENDED))?;
            }
            if let Some(message) = message {
                actions.append(&message)?;
            }
        }
        for closed in turn.answers() {
            let Some(result) = closed.tool_result() else {
                continue;
            };
            let settled = match closed.body["server"].as_str() {
                // Its files are saved already.
                Some(FILES) => Some(result),
                _ => {
                    let key = (&*closed.call.id.0, called(closed));
                    let settled = toolbox.settle(run, turn, actions, config, result, key);
                    settled.await?
                }
            };
            if let Some(result) = settled {
                actions.append(&result)?;
            }
        }
        for closed in &turn.closed {
            match (closed.answer(), closed.summary()) {
                (Some(Ok(_)), _) if turn.cut_again() => actions.fail(over_limit(config.max_tokens)),
                (Some(Ok(answer)), _) => actions.follow(&answer, config)?,
                (Some(Err(reason)), _) if closed.overflowed() => {
                    let nodes = actions.nodes(run, turn).await?;
                    match config.compacts(&nodes, true) {
                        Some(at) => actions.compact(SUMMARISE, at, config),
                        None => actions.fail(reason),
                    }
                }
                (Some(Err(reason)), _) | (_, Some(Err(reason))) => actions.fail(reason),
                (_, Some(Ok(summary))) => {
                    let cut = closed.call.from != turn.branch.tip;
                    let summary = Message::note(prompts::summary(&summary, cut));
                    let path = path(&turn.nodes)?;
                    actions.reset(None);
                    actions.config(config)?;
                    for message in compacted(summary, &path, config.kept_limit()) {
                        actions.append(&message)?;
                    }
                }
                _ => {}
            }
        }
        if config.codemode.is_some() && turn.model_asked() && !actions.closed() {
            toolbox.run_scripts(run, turn, actions, config).await?;
        }
        if actions.idle() {
            for closed in &turn.pending {
                let key = (&*closed.call.id.0, "subagent");
                let heard = closed.heard();
                let settled = toolbox.settle(run, turn, actions, config, heard, key);
                if let Some(heard) = settled.await? {
                    actions.append(&heard)?;
                }
            }
        }
        if actions.idle() {
            let nodes = actions.nodes(run, turn).await?;
            let answer = nodes
                .last()
                .and_then(|tip| Message::deserialize(&tip.body).ok());
            let answer = answer.filter(|answer| answer.role == Role::Assistant);
            let asked = turn.model_calls();
            match (answer, config.compacts(&nodes, false)) {
                (Some(_), _) if actions.waits() => {}
                (Some(answer), _) if answer.tool_calls().is_empty() => actions.finish(answer)?,
                _ if !unanswered(&nodes).is_empty() => {}
                _ if config.max_model_calls.is_some_and(|max| asked >= max) => {
                    actions.fail(prompts::too_many_model_calls(asked))
                }
                (_, Some(at)) => actions.compact(SUMMARISE, at, config),
                _ if config.max_model_calls == Some(asked + 1) => {
                    if asked > 0 {
                        actions.append(&Message::note(prompts::last_call(asked + 1)))?;
                    }
                    actions.ask_model(&ModelCall {
                        no_tools: true,
                        ..call.clone()
                    })?
                }
                _ => actions.ask_model(call)?,
            }
        }
        Ok(())
    }
}

/// What the call `closed` is called, to name its files by: its tool's
/// name, or `subagent`.
fn called(closed: &Closed) -> &str {
    match closed.body["name"].as_str() {
        Some(name) => name,
        None if closed.call.kind == BRANCH => "subagent",
        None => &closed.call.kind,
    }
}

/// The update of `config`'s `tools`, `deferred` and `servers` that
/// `listed`, its servers' closed `tools/list` calls, make, and `config`
/// with it. It keeps a client's tools, adds each listed server's that
/// `reach` has, deferred if `config` defers, and the section saying what each server is
/// for, with what `volumes` have, and offers the file tools, with sessions the
/// tool that reads them, below
/// `max_depth` the `subagent` tool, and with any deferred, `tool_search` and
/// `call_tool`, all kept by name. Refused if two tools have one name, or it
/// fails [`Config::check`].
fn update(
    config: &Config,
    reach: &Reach,
    listed: &[&Closed],
    volumes: &[(String, Option<String>)],
) -> Result<(Value, Config), String> {
    let theirs = |tools: &[Tool]| {
        let tools = tools.iter().filter(|tool| tool.kind == CLIENT);
        tools.cloned().collect()
    };
    let mut offered = Config {
        tools: theirs(&config.tools),
        deferred: theirs(&config.deferred),
        ..config.clone()
    };
    let mut listed = listed.to_vec();
    listed.sort_by_key(|closed| closed.body["server"].as_str().map(str::to_owned));
    let mut about = Vec::new();
    for closed in listed
        .into_iter()
        .filter(|closed| closed.outcome == Outcome::Ok)
    {
        let server = closed.body["server"].as_str().unwrap_or_default();
        let tools = match mcp_tools(server, &closed.result) {
            Ok(tools) => tools,
            Err(error) => {
                tracing::warn!(%error, server, "left out a server whose list is not MCP's");
                continue;
            }
        };
        for tool in tools
            .into_iter()
            .filter(|tool| reach.has(server, tool.annotations.as_ref()))
        {
            offered.offer(tool, config.defer)?;
        }
        let said = |key: &str| closed.result[key].as_str().map(str::to_owned);
        let said = said("description").or(said("instructions"));
        about.extend(said.map(|said| format!("- {server}: {}", said.trim())));
    }
    for tool in files::tools(config.send_files)? {
        offered.offer(tool, false)?;
    }
    if !reach.sessions.is_empty() {
        for tool in session::tools()? {
            offered.offer(tool, false)?;
        }
    }
    if let Some(tool) = subagent_tool(&config.subagents).filter(|_| config.depth < config.max_depth)
    {
        offered.offer(tool, false)?;
    }
    if !offered.deferred.is_empty() {
        offered.offer(tool_search(), false)?;
        offered.offer(call_tool(), false)?;
    }
    offered.sort_tools();
    about.push(format!("- {FILES}: {}", files::about(volumes)));
    offered.servers = prompts::servers(&about);
    offered.check()?;
    let update = json!({
        "tools": offered.tools,
        "deferred": offered.deferred,
        "servers": offered.servers,
    });
    Ok((update, offered))
}

/// A server the owner can use: one that takes no sign-in, or that the owner
/// has signed in to and can still use.
fn usable(connection: &Value) -> bool {
    let signed_in = connection.get("connected_at").is_some() && connection.get("error").is_none();
    connection["auth"] != "oauth" || signed_in
}

/// A call of `kind` with `body` lists an MCP server's tools.
fn lists_tools(kind: &str, body: &Value) -> bool {
    kind == MCP && body["method"] == TOOLS_LIST
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}
