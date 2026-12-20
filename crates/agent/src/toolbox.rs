use std::sync::Arc;

use serde_json::{Map, Value};
use substructure::BRANCH;
use substructure_host::{Blobs, Run};

use crate::attachment::{File, file, output};
use crate::{
    Actions, CALL_TOOL, Config, Connections, Message, Part, Role, TOOL_SEARCH, Tool, search,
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
        for (id, name, arguments) in tool_calls {
            let Some(tool) = config.tool(name) else {
                actions.append(&Message::failed(id, format!("no tool is named {name}")))?;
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
                    actions.append(&found.await?)?;
                }
                CALL_TOOL => actions.call_tool(id, &arguments, config)?,
                _ => actions.run_tool(tool, id, &arguments),
            }
        }
        Ok(())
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
        false => Err(format!(
            "{}'s arguments are wrong: {}",
            tool.name,
            wrong.join("; ")
        )),
    }
}
