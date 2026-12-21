use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use substructure::{BRANCH, Outcome};
use substructure_host::{Blobs, Run};

use crate::attachment::{File, file, output};
use crate::blob::stored;
use crate::code;
use crate::error::say;
use crate::{
    Actions, CALL_TOOL, Closed, Config, Connections, Message, Part, RUN_CODE, Role, TOOL_SEARCH,
    Tool, Turn, prompts, search, unanswered,
};

/// What workers are built from: the blobs, parts that read and write
/// them, and the owner's connections.
#[derive(Clone)]
pub struct Toolbox {
    blobs: Arc<dyn Blobs>,
    connections: Arc<Connections>,
}

impl Toolbox {
    pub fn new(blobs: Arc<dyn Blobs>, connections: Arc<Connections>) -> Self {
        Self { blobs, connections }
    }

    /// `run`'s owner's connections, as [`Connections::of`] has them.
    pub async fn connections(&self, run: &Run) -> Result<Map<String, Value>, String> {
        self.connections.of(&run.owner).await
    }

    /// Appends the model's `answer`, then runs each tool call with the tool
    /// of that name in `config`, sent or deferred, or gives it a failed
    /// result if there is none. A `call_tool` runs as
    /// [`Actions::call_tool`] says, and a `tool_search` is answered with
    /// [`search`], attached as `config` says. A call whose arguments, or a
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
    ) -> Result<(), String> {
        let before = actions.tip();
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
                BRANCH => actions.run_subagent(id, &arguments, before.clone(), config)?,
                TOOL_SEARCH => {
                    let found = search(id, &arguments, config);
                    let found = self.attach(tenant, found, |file| config.not_shown(file));
                    let found = found.await?;
                    actions.answered_tool(tool, id, &arguments, &found.content)?;
                    actions.append(&found)?;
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
    /// came.
    pub async fn run_scripts(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
        config: &Config,
    ) -> Result<(), String> {
        let nodes = actions.nodes(run, turn).await?;
        let open = unanswered(&nodes);
        let answer = nodes
            .iter()
            .rev()
            .find(|node| node.body["role"] == "assistant");
        let Some(node) = answer else {
            return Ok(());
        };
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
                match closed.call.kind == TOOL_SEARCH {
                    true => _ = searched.insert(n, self.text(tenant, closed).await?),
                    false => results.push((n, self.value(tenant, closed).await)),
                }
            }
            let script = code::script(config, turn.id(), id, code, now, results, searched);
            let ran = tokio::task::spawn_blocking(move || code::run(script)).await;
            let ran = ran.unwrap_or_else(|stopped| code::Ran {
                asked: Vec::new(),
                end: code::End::Failed(prompts::stopped(&stopped.to_string())),
            });
            let nodes = (Some(node.id.clone()), node.parent.clone());
            if let Some(result) = code::act(actions, config, turn, id, nodes, &answered, ran)? {
                let result = self.attach(tenant, result, |file| config.not_shown(file));
                actions.append(&result.await?)?;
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

    /// `message` with each file's size read from `tenant`'s blobs. A file
    /// `not_shown` gives text for is kept, not shown, and named by that
    /// text after it. A result's text, a tool's or a background subagent's,
    /// is judged as a `text/plain` file, whether inline or kept in the
    /// blobs, and text not shown is kept there. Refused if a file is not
    /// stored.
    pub async fn attach(
        &self,
        tenant: &str,
        message: Message,
        mut not_shown: impl FnMut(&File) -> Option<String> + Send,
    ) -> Result<Message, String> {
        let tool = message.role == Role::Tool || message.call_id.is_some();
        let blobs = &*self.blobs;
        let mut content = Vec::with_capacity(message.content.len());
        for part in message.content {
            let (part, named) = match part {
                Part::Blob {
                    hash, mime, name, ..
                } => file(blobs, tenant, hash, mime, name, &mut not_shown).await?,
                Part::Text { text, blob, .. } if tool && (!text.is_empty() || blob.is_some()) => {
                    output(blobs, tenant, text, blob, &mut not_shown).await?
                }
                part => (part, None),
            };
            content.push(part);
            content.extend(named);
        }
        Ok(Message { content, ..message })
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
