use std::sync::Arc;

use actor_host::{Blobs, Run};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use substructure::{BRANCH, NodeId, Outcome};

use crate::attachment::{File, file, output};
use crate::blob::stored;
use crate::error::say;
use crate::{
    AGENT, Actions, CALL_TOOL, Config, Message, Part, Resolved, Role, State, TOOL_SEARCH, Turn,
    WAIT, fold, search,
};

/// What workers are built from: the blobs, and parts that read and write
/// them.
#[derive(Clone)]
pub struct Toolbox {
    blobs: Arc<dyn Blobs>,
}

impl Toolbox {
    pub fn new(blobs: Arc<dyn Blobs>) -> Self {
        Self { blobs }
    }

    pub fn blobs(&self) -> &dyn Blobs {
        &*self.blobs
    }

    /// The config of the path to `tip`, as [`fold`] reads it.
    pub async fn config(&self, run: &Run, tip: Option<&NodeId>) -> Result<Option<Config>, String> {
        fold(run, &*self.blobs, tip).await
    }

    /// Stores `value` as JSON, keys sorted, and gives its hash: equal values
    /// have one.
    pub async fn store(&self, value: &impl Serialize) -> Result<String, String> {
        let value = serde_json::to_value(value).map_err(say)?;
        let bytes = serde_json::to_vec(&value).map_err(say)?;
        Ok(self.blobs.put(bytes).await.map_err(say)?.hash)
    }

    /// The JSON stored as `hash`.
    pub async fn load<T: DeserializeOwned>(&self, hash: &str) -> Result<T, String> {
        serde_json::from_slice(&stored(&*self.blobs, hash).await?).map_err(say)
    }

    /// Appends `config` to the path: a full config, or an update of the
    /// fields it has.
    pub async fn configure(
        &self,
        actions: &mut Actions,
        config: &impl Serialize,
        full: bool,
    ) -> Result<(), String> {
        actions.config(&self.store(config).await?, full);
        Ok(())
    }

    /// Agent `name`, as an `agent` call under the turn's request reads it:
    /// none while it runs, after making it if it is not made. Refused if it
    /// failed.
    pub async fn read_agent(
        &self,
        turn: &Turn,
        actions: &mut Actions,
        name: &str,
    ) -> Result<Option<Resolved>, String> {
        let read = turn.closed.iter().find(|closed| closed.call.kind == AGENT);
        match read {
            Some(read) if read.outcome == Outcome::Ok => {
                let hash = read.result["blob"].as_str().unwrap_or_default();
                Ok(Some(self.load(hash).await?))
            }
            Some(read) => Err(read.reason()),
            None if turn.made(AGENT) => Ok(None),
            None => {
                actions.call(AGENT, json!({ "agent": name }));
                Ok(None)
            }
        }
    }

    /// Appends the model's `answer`, then runs each tool call with the tool
    /// of that name in `config`, sent or deferred, or gives it a failed
    /// result if there is none. A `call_tool` runs as
    /// [`Actions::call_tool`] says, and a `tool_search` is answered with
    /// [`search`], attached as `config` says. Subagents start as `state`
    /// says, a forked one at the node before the answer. An answer with no
    /// tool calls finishes the request.
    pub async fn follow(
        &self,
        actions: &mut Actions,
        answer: &Message,
        config: &Config,
        state: &mut State,
    ) -> Result<(), String> {
        let before = actions.tip();
        actions.append(answer);
        let tool_calls = answer.tool_calls();
        if tool_calls.is_empty() {
            actions.finish(answer);
        }
        for (id, name, arguments) in tool_calls {
            match config.tool(name) {
                Some(tool) if tool.kind == BRANCH => {
                    let at = before.clone();
                    actions.run_subagent(tool, id, &arguments, at, config, state)
                }
                Some(tool) if tool.kind == WAIT => actions.wait(tool, id, &arguments, state),
                Some(tool) if tool.kind == TOOL_SEARCH => {
                    let found = search(id, &arguments, config);
                    let shown = &mut state.shown;
                    let found = self.attach(found, |file| config.not_shown(file, shown));
                    actions.append(&found.await?);
                }
                Some(tool) if tool.kind == CALL_TOOL => actions.call_tool(id, &arguments, config),
                Some(tool) => actions.run_tool(tool, id, &arguments),
                None => actions.append(&Message::failed(id, format!("no tool is named {name}"))),
            }
        }
        Ok(())
    }

    /// `message` with each file's size read from the blobs. A file
    /// `not_shown` gives text for is kept, not shown, and named by that
    /// text after it. A tool result's text is judged as a `text/plain`
    /// file, whether inline or kept in the blobs, and text not shown is
    /// kept there. Refused if a file is not stored.
    pub async fn attach(
        &self,
        message: Message,
        mut not_shown: impl FnMut(&File) -> Option<String> + Send,
    ) -> Result<Message, String> {
        let (blobs, tool) = (&*self.blobs, message.role == Role::Tool);
        let mut content = Vec::with_capacity(message.content.len());
        for part in message.content {
            let (part, named) = match part {
                Part::Blob {
                    hash, mime, name, ..
                } => file(blobs, hash, mime, name, &mut not_shown).await?,
                Part::Text { text, blob, .. } if tool && (!text.is_empty() || blob.is_some()) => {
                    output(blobs, text, blob, &mut not_shown).await?
                }
                part => (part, None),
            };
            content.push(part);
            content.extend(named);
        }
        Ok(Message { content, ..message })
    }
}
