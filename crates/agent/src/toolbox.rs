use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use substructure::{CallId, Outcome};
use substructure_host::{Blobs, Run};

use crate::attachment::attach;
use crate::blob::stored;
use crate::code;
use crate::error::say;
use crate::{
    Actions, Catalog, Closed, Config, Connections, FILE_SAVE, FILES, Message, Part, RUN_CODE,
    Reach, TOOL_SEARCH, Tool, Turn, prompts, said, unanswered,
};

/// What workers are built from: the catalog, the blobs, and the owner's
/// connections.
#[derive(Clone)]
pub struct Toolbox {
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    connections: Arc<Connections>,
}

impl Toolbox {
    pub fn new(
        catalog: Arc<dyn Catalog>,
        blobs: Arc<dyn Blobs>,
        connections: Arc<Connections>,
    ) -> Self {
        Self {
            catalog,
            blobs,
            connections,
        }
    }

    /// `message` as the model gets it, as [`attach`] says, once its files
    /// are saved. Until then none: call `key/saved` of `turn` saves them,
    /// made if it is not yet.
    pub async fn settle(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
        config: &Config,
        message: Message,
        (key, called): (&str, &str),
    ) -> Result<Option<Message>, String> {
        let id = CallId(format!("{key}/saved"));
        let saved = turn.finished.iter().find(|closed| closed.call.id == id);
        let at = saved.map(saved_at).transpose()?;
        let blobs = (&*self.blobs, run.owner.tenant.as_str());
        let at_or_none = at.as_deref().unwrap_or_default();
        let (message, files) = attach(blobs, message, config, called, at_or_none).await?;
        if files.is_empty() || at.is_some() {
            return Ok(Some(message));
        }
        if !turn.calls().iter().any(|(call, _)| call.id == id) {
            actions.call_server(id, FILES, FILE_SAVE, json!({ "files": files }));
        }
        Ok(None)
    }

    /// Each volume of `config`, and what it has.
    pub async fn volumes(
        &self,
        run: &Run,
        config: &Config,
    ) -> Result<Vec<(String, Option<String>)>, String> {
        let mut volumes = Vec::new();
        for name in self.reach(run, config).await?.volumes {
            let volume = self.catalog.volume(&run.owner.tenant, &name).await?;
            let volume = volume.ok_or_else(|| format!("no volume is named {name}"))?;
            volumes.push((name, volume.description));
        }
        Ok(volumes)
    }

    /// What `config` reaches.
    pub async fn reach(&self, run: &Run, config: &Config) -> Result<Reach, String> {
        Reach::of(&*self.catalog, &run.owner.tenant, config).await
    }

    /// `run`'s owner's connections, as [`Connections::of`] has them.
    pub async fn connections(&self, run: &Run) -> Result<Map<String, Value>, String> {
        self.connections.of(&run.owner).await
    }

    /// Runs the script of each `run_code` call of the last answer on the
    /// path, as `actions` leave it, that no result answers, given the
    /// results its calls have in `turn`, as [`code`] says: makes the calls
    /// it asks for that are not made, and once it ends, appends its result,
    /// with the files it returned of those its calls gave it.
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
            .rposition(|node| node.body["role"] == "assistant");
        let Some(at) = answer else {
            return Ok(());
        };
        let node = &nodes[at];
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
            let mut given = HashMap::new();
            for (n, closed) in code::results(turn, id) {
                answered.push(n);
                match closed.call.kind.as_str() {
                    TOOL_SEARCH => _ = searched.insert(n, self.text(tenant, closed).await?),
                    _ => {
                        for file in files(closed) {
                            let saved = closed.body["server"] == FILES;
                            given.extend(file.blob().cloned().map(|hash| (hash, (saved, file))));
                        }
                        results.push((n, self.value(tenant, closed).await));
                    }
                }
            }
            let script = code::script(config, turn.id(), id, code, now, results, searched);
            let ran = tokio::task::spawn_blocking(move || code::run(script)).await;
            let ran = ran.unwrap_or_else(|stopped| code::Ran {
                asked: Vec::new(),
                files: Vec::new(),
                end: code::End::Failed(prompts::stopped(&stopped.to_string())),
            });
            let nodes = (Some(node.id.clone()), node.parent.clone());
            let returned = ran.files.iter().filter_map(|hash| given.remove(hash));
            let (saved, new): (Vec<_>, Vec<_>) = returned.partition(|(saved, _)| *saved);
            if let Some(mut result) = code::act(actions, config, turn, id, nodes, &answered, ran)? {
                let key = (&*format!("{}/{id}", turn.id().0), RUN_CODE);
                result.content.extend(new.into_iter().map(|(_, file)| file));
                let settled = self.settle(run, turn, actions, config, result, key);
                if let Some(mut result) = settled.await? {
                    result
                        .content
                        .extend(saved.into_iter().map(|(_, file)| file));
                    actions.append(&result)?;
                }
            }
        }
        Ok(())
    }

    /// What a script's call that closed gives it: its result's text,
    /// parsed when it is JSON, or its one file, or a list if it has more;
    /// or if it failed, that text.
    async fn value(&self, tenant: &str, closed: &Closed) -> Result<Value, String> {
        let text = self.text(tenant, closed).await?;
        if closed.outcome != Outcome::Ok {
            return Err(text);
        }
        let files = files(closed).into_iter().map(serde_json::to_value);
        let mut files: Vec<Value> = files.collect::<Result<_, _>>().map_err(say)?;
        if text.is_empty() && files.len() == 1 {
            return Ok(files.remove(0));
        }
        let said = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok(match files.is_empty() {
            true => said,
            false => std::iter::once(said).chain(files).collect(),
        })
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

/// The files of `closed`'s result that are for the model.
fn files(closed: &Closed) -> Vec<Part> {
    let result = closed.tool_result().filter(|result| !result.error);
    let content = result.map(|result| result.content).unwrap_or_default();
    let shown = |part: &Part| matches!(part, Part::Blob { shown: true, .. });
    content.into_iter().filter(shown).collect()
}

/// The ref `closed`, a `file_save` call, saved at.
fn saved_at(closed: &Closed) -> Result<String, String> {
    let said = match closed.outcome {
        Outcome::Ok => said(&closed.result),
        _ => return Err(format!("could not save files: {}", closed.reason())),
    };
    let saved: Value = serde_json::from_str(&said).map_err(say)?;
    let at = saved["ref"].as_str().map(str::to_owned);
    at.ok_or_else(|| "saved files have no ref".into())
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
