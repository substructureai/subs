use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use substructure::{BRANCH, Outcome};
use substructure_host::{Blobs, Run};

use crate::attachment::attach;
use crate::blob::stored;
use crate::code;
use crate::error::say;
use crate::files::{self, Outbox, Reads};
use crate::over::ScriptFiles;
use crate::space::{Space, Spaces};
use crate::{
    Actions, CALL_TOOL, Closed, Config, Connections, FILES, Message, Part, RUN_CODE, TOOL_SEARCH,
    Tool, Turn, fold, prompts, search, unanswered,
};

/// What workers are built from: the blobs, the sessions' files, parts that
/// read and write them, and the owner's connections.
#[derive(Clone)]
pub struct Toolbox {
    blobs: Arc<dyn Blobs>,
    spaces: Spaces,
    connections: Arc<Connections>,
}

impl Toolbox {
    pub fn new(blobs: Arc<dyn Blobs>, spaces: Spaces, connections: Arc<Connections>) -> Self {
        Self {
            blobs,
            spaces,
            connections,
        }
    }

    /// The files of the path `config` is of, as [`Spaces::open`] has them,
    /// after the config change that moves them, if any.
    pub async fn files(
        &self,
        run: &Run,
        actions: &mut Actions,
        config: &Config,
    ) -> Result<Space, String> {
        let at = config.workspace.clone();
        let space = self.spaces.open(run, at, &config.mounts).await?;
        actions.had_files_at(config.workspace.as_ref());
        actions.files_at(space.at())?;
        Ok(space)
    }

    /// Appends `message` with its files added to `space`, as [`attach`]
    /// says, after the config change that adds them, if any.
    pub async fn add(
        &self,
        tenant: &str,
        actions: &mut Actions,
        config: &Config,
        space: &mut Space,
        message: Message,
        called: &str,
    ) -> Result<(), String> {
        let blobs = (&*self.blobs, tenant);
        let message = attach(blobs, space, message, config, called).await?;
        actions.files_at(space.at())?;
        actions.append(&message)
    }

    /// Every file of `space`, as `file_list` lists them, if it has any, but
    /// for those of mounts.
    pub async fn listing(&self, space: &Space) -> Result<Option<String>, String> {
        let kept = space.kept().await.map_err(say)?;
        Ok((!kept.is_empty()).then(|| files::listing("", &kept)))
    }

    /// Each mount of `config`, and what it is.
    pub async fn mounts(
        &self,
        run: &Run,
        config: &Config,
    ) -> Result<Vec<(String, Option<String>)>, String> {
        let mut mounts = Vec::new();
        for name in &config.mounts {
            let mount = self.spaces.mounts().mount(&run.owner.tenant, name).await?;
            mounts.push((name.clone(), mount.description));
        }
        Ok(mounts)
    }

    fn outbox(&self, tenant: &str) -> Outbox {
        Outbox {
            blobs: self.blobs.clone(),
            tenant: tenant.to_owned(),
        }
    }

    /// `run`'s owner's connections, as [`Connections::of`] has them.
    pub async fn connections(&self, run: &Run) -> Result<Map<String, Value>, String> {
        self.connections.of(&run.owner).await
    }

    /// Appends the model's `answer`, then runs each tool call with the tool
    /// of that name in `config`, sent or deferred, or gives it a failed
    /// result if there is none. A `call_tool` runs as
    /// [`Actions::call_tool`] says, and a `tool_search` is answered with
    /// [`search`], added as [`Toolbox::add`] says, and a file tool's on
    /// `space`. A subagent shares it, so it is made first. A call whose arguments, or a
    /// `call_tool`'s for the tool it names, fail [`check`] runs nothing,
    /// and its result says why. A forked subagent starts at the node
    /// before the answer. An answer with no tool calls finishes
    /// the request, unless it [`waits`](Actions::waits) for a background
    /// subagent.
    pub async fn follow(
        &self,
        tenant: &str,
        actions: &mut Actions,
        answer: &Message,
        config: &Config,
        space: &mut Space,
    ) -> Result<(), String> {
        let (before, outbox) = (actions.tip(), self.outbox(tenant));
        actions.append(answer)?;
        let tool_calls = answer.tool_calls();
        if tool_calls.is_empty() && !actions.waits() {
            actions.finish(answer)?;
        }
        if config.codemode.is_some() {
            let direct = tool_calls.iter().filter(|(_, name, _)| *name != RUN_CODE);
            for (id, name, _) in direct {
                actions.append(&Message::failed(*id, code::direct(name, config)))?;
            }
            return Ok(());
        }
        for (id, name, arguments) in tool_calls {
            let Some(tool) = config.tool(name) else {
                actions.append(&Message::failed(id, prompts::no_tool(name)))?;
                continue;
            };
            let named = config
                .deferred
                .iter()
                .find(|t| arguments["name"] == t.name.as_str());
            let checked = check(tool, &arguments).and_then(|()| match named {
                Some(named) if tool.kind == CALL_TOOL => check(named, &arguments["arguments"]),
                _ => Ok(()),
            });
            if let Err(wrong) = checked {
                actions.append(&Message::failed(id, wrong))?;
                continue;
            }
            match tool.kind.as_str() {
                BRANCH => {
                    if config.subagent(&arguments).is_ok() {
                        space.make().await.map_err(say)?;
                        actions.files_at(space.at())?;
                    }
                    actions.run_subagent(id, &arguments, before.clone(), config)?;
                }
                TOOL_SEARCH => {
                    let found = search(id, &arguments, config);
                    actions.answered_tool(tool, id, &arguments, Ok(&found.content))?;
                    self.add(tenant, actions, config, space, found, TOOL_SEARCH)
                        .await?;
                }
                FILES => {
                    let reads = Reads::Model(config.result_limit());
                    let answered = files::answer(space, &outbox, name, &arguments, reads).await;
                    let logged = answered.as_ref().map(|answer| &answer.logged[..]);
                    actions.answered_tool(
                        tool,
                        id,
                        &arguments,
                        logged.map_err(|reason| reason.as_str()),
                    )?;
                    actions.files_at(space.at())?;
                    actions.append(&match answered {
                        Ok(answer) => Message::tool(id, answer.text),
                        Err(reason) => Message::failed(id, reason),
                    })?;
                }
                CALL_TOOL => actions.call_tool(id, &arguments, config)?,
                _ => actions.run_tool(tool, id, &arguments),
            }
        }
        Ok(())
    }

    /// Runs the script of each `run_code` call of the last answer on the
    /// path, as `actions` leave it, that no result answers, given the
    /// results its calls have in `turn`, as [`code`] says: makes the calls
    /// it asks for that are not made, and once it ends, appends its result.
    /// One with no `code` fails. Its `Date` is when the model's answer
    /// came, and its files those then, with what it writes, which is saved
    /// to `space` after each run.
    pub async fn run_scripts(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
        config: &Config,
        space: &mut Space,
    ) -> Result<(), String> {
        let nodes = actions.nodes(run, turn).await?;
        let open = unanswered(&nodes);
        let answer = nodes
            .iter()
            .rposition(|node| node.body["role"] == "assistant");
        let Some(at) = answer else {
            return Ok(());
        };
        let node = &nodes[at];
        let then = fold(&nodes[..=at])?.and_then(|config| config.workspace);
        let answer = Message::deserialize(&node.body).map_err(say)?;
        let scripts = answer.tool_calls().into_iter();
        let scripts =
            scripts.filter(|(id, name, _)| *name == RUN_CODE && open.iter().any(|o| o == id));
        let tenant = &run.owner.tenant;
        for (id, _, arguments) in scripts {
            let Some(code) = arguments["code"].as_str() else {
                actions.append(&Message::failed(id, prompts::NO_CODE))?;
                continue;
            };
            let asked = |closed: &&Closed| {
                let answer = closed.answer().and_then(Result::ok);
                answer
                    .is_some_and(|answer| answer.tool_calls().iter().any(|(call, ..)| *call == id))
            };
            let now = turn
                .finished
                .iter()
                .find(asked)
                .map_or(0, |closed| closed.at.0);
            let mut answered = Vec::new();
            let mut results = Vec::new();
            let mut searched = HashMap::new();
            for (n, closed) in code::results(turn, id) {
                answered.push(n);
                match closed.call.kind.as_str() {
                    TOOL_SEARCH => _ = searched.insert(n, self.text(tenant, closed).await?),
                    FILES => {}
                    _ => results.push((n, self.value(tenant, closed).await)),
                }
            }
            let files = Arc::new(ScriptFiles::new(
                space.snapshot(then.clone()),
                self.outbox(tenant),
            ));
            let theirs = files.clone();
            let theirs: code::Files = Arc::new(move |name, input| theirs.answer(name, input));
            let script = code::script(config, turn.id(), id, code, now, results, searched, theirs);
            let ran = tokio::task::spawn_blocking(move || code::run(script)).await;
            files.save(space).await?;
            let ran = ran.unwrap_or_else(|stopped| code::Ran {
                asked: Vec::new(),
                end: code::End::Failed(prompts::stopped(&stopped.to_string())),
            });
            let starts = |asked: &code::Asked| {
                asked.answer.is_none() && config.subagent(&asked.input).is_ok()
            };
            if ran
                .asked
                .iter()
                .any(|asked| asked.path == ["subagent"] && starts(asked))
            {
                space.make().await.map_err(say)?;
            }
            actions.files_at(space.at())?;
            let nodes = (Some(node.id.clone()), node.parent.clone());
            if let Some(result) = code::act(actions, config, turn, id, nodes, &answered, ran)? {
                self.add(tenant, actions, config, space, result, RUN_CODE)
                    .await?;
            }
        }
        Ok(())
    }

    /// What a script's call that closed gives it: its result's text,
    /// parsed when it is JSON; or if it failed, that text.
    async fn value(&self, tenant: &str, closed: &Closed) -> Result<Value, String> {
        let text = self.text(tenant, closed).await?;
        match closed.outcome == Outcome::Ok {
            true => Ok(serde_json::from_str(&text).unwrap_or(Value::String(text))),
            false => Err(text),
        }
    }

    /// The text of a script's call's result, read from the blobs where
    /// kept. Files are left out.
    async fn text(&self, tenant: &str, closed: &Closed) -> Result<String, String> {
        let result = closed
            .tool_result()
            .ok_or("the call answers no tool call")?;
        let mut text = Vec::new();
        for part in result.content {
            match part {
                Part::Text {
                    blob: Some(hash), ..
                } => {
                    let bytes = stored(&*self.blobs, tenant, &hash).await?;
                    text.push(String::from_utf8_lossy(&bytes).into_owned());
                }
                Part::Text { text: said, .. } => text.push(said),
                _ => {}
            }
        }
        Ok(text.join("\n"))
    }
}

/// Refused, saying what is wrong, if `arguments` do not match `tool`'s
/// input schema. A schema that does not compile, or names a remote `$ref`,
/// checks nothing.
pub fn check(tool: &Tool, arguments: &Value) -> Result<(), String> {
    let Ok(schema) = jsonschema::validator_for(&tool.input_schema) else {
        return Ok(());
    };
    let wrong: Vec<String> = schema
        .iter_errors(arguments)
        .take(3)
        .map(|error| match error.instance_path().to_string() {
            at if at.is_empty() => error.to_string(),
            at => format!("{at}: {error}"),
        })
        .collect();
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(prompts::wrong_arguments(&tool.name, &wrong)),
    }
}
