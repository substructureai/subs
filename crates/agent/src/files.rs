use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rmcp::model::{
    Annotations, CallToolResult, ContentBlock, EmbeddedResource, JsonObject, ResourceContents, Role,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::Time;
use substructure_host::{Blobs, Owner, Run};
use substructure_volumes::{Caller, Can, Change, Connect, Error, MAIN, Metadata, Reach, Volumes};
use substructure_volumes_mcp::{
    self as shared, ABOUT, Asked, BYTES, Failed, Host, LINES, Opened, answered, saved, tool,
};

use crate::blob::stored;
use crate::error::say;
use crate::source::Sources;
use crate::{
    Catalog, Config, File, Reach as Reached, Tool, fold, mcp_tools, nodes, prompts, session,
};

/// The MCP server of files, which runs in this process.
pub const FILES: &str = "files";

/// Its tool that sends a file to the person.
pub const FILE_SEND: &str = "file_send";

/// Its tool that keeps a message's files, which no model is offered.
pub const FILE_SAVE: &str = "file_save";

/// The most bytes of text a script's call is answered with.
const SCRIPT_BYTES: u64 = 1 << 20;

/// What each snapshot is marked with: the session, the branch and the call
/// that made it.
const SESSION: &str = "subs.session";
const BRANCH: &str = "subs.branch";
const CALL: &str = "subs.call";

/// The metadata that says which volume of the catalog a volume is.
const VOLUME: &str = "subs.volume";

/// How long a connection lasts, and how long before its end another is
/// made, in ms.
const LASTS: u64 = 24 * 60 * 60 * 1000;
const RENEWED: u64 = 60 * 60 * 1000;

/// Files with history: each session's own, its owner's, in a volume named by
/// the session's id, and the volumes of the catalog, each tenant's. The one
/// part of the agent that knows where they are.
#[derive(Clone)]
pub struct Files {
    all: Volumes,
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    sources: Sources,
    agents: Arc<Mutex<Agents>>,
}

/// Each owner's connections, and when each ends.
type Agents = HashMap<(String, Can), (Caller, u64)>;

/// The files one call works on.
struct Session<'a> {
    files: &'a Files,
    run: &'a Run,
    config: Option<Config>,
}

/// The tools a model is offered, with one to send files if `send`.
pub fn tools(send: bool) -> Result<Vec<Tool>, String> {
    let mut tools = shared::tools::<Session>();
    if send {
        tools.push(tool::<Session, Send>());
    }
    mcp_tools(FILES, &json!({ "tools": tools }))
}

/// The tools that read `volumes`, and with `sessions`, a session's files,
/// each asked which, for a client with no files of its own.
pub fn reading(volumes: &[String], sessions: bool) -> Vec<rmcp::model::Tool> {
    let mut tools = shared::tools::<Session>();
    tools.retain(|tool| {
        let hints = tool.annotations.as_ref();
        hints.is_some_and(|hints| hints.read_only_hint == Some(true))
    });
    for tool in &mut tools {
        let schema = Arc::make_mut(&mut tool.input_schema);
        let volume = match sessions {
            true => json!({"type": "string", "minLength": 1,
                "description": prompts::volume_or_session(volumes)}),
            false => json!({"type": "string", "enum": volumes, "description": prompts::VOLUME}),
        };
        if let Some(Value::Object(properties)) = schema.get_mut("properties") {
            properties.insert("volume".into(), volume);
        }
        if let Some(Value::Array(required)) = schema.get_mut("required") {
            required.push(json!("volume"));
        }
    }
    tools
}

/// What a model is told of the tools, and of `volumes`, each with what it
/// has.
pub fn about(volumes: &[(String, Option<String>)]) -> String {
    prompts::files(ABOUT, volumes)
}

impl Files {
    pub fn new(
        all: Volumes,
        catalog: Arc<dyn Catalog>,
        blobs: Arc<dyn Blobs>,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            all,
            catalog,
            blobs,
            sources: Sources::new()?,
            agents: Arc::default(),
        })
    }

    /// What tool `name` answers `arguments` with, for the call of `run`,
    /// which reaches the volumes of the config it was made with.
    pub async fn call(
        &self,
        run: &Run,
        name: &str,
        arguments: JsonObject,
    ) -> Result<CallToolResult, String> {
        let session = &Session {
            files: self,
            run,
            config: fold(&nodes(run, run.call.from.as_ref()).await?)?,
        };
        let path = arguments.get("path").and_then(Value::as_str);
        let path = path.unwrap_or_default().to_owned();
        let answered = match name {
            FILE_SEND => return Ok(answered::<_, Send>(session, arguments).await),
            FILE_SAVE => return Ok(answered::<_, Save>(session, arguments).await),
            name => shared::call(session, name, arguments)
                .await
                .ok_or_else(|| prompts::no_tool(name))?,
        };
        Ok(match session.refuses(&answered) {
            Some(why) => {
                let said = prompts::cannot_read(&path, &why);
                CallToolResult::error(vec![ContentBlock::text(said)])
            }
            None => answered,
        })
    }

    /// The volume of the catalog named `name`, as an agent that edits it.
    async fn volume(
        &self,
        tenant: &str,
        name: &str,
        refs: &[&str],
    ) -> Result<(Caller, String), String> {
        let settings = self.catalog.volume(tenant, name).await?;
        let settings = settings.ok_or_else(|| format!("no volume is named {name}"))?;
        let owner = keeper(tenant);
        let person = self.all.person(&owner).await.map_err(say)?;
        let person = Caller::Person(person);
        let mark = Metadata::from([(VOLUME, name)]);
        let volume = self.all.find_or_create(&person, name, mark).await;
        let volume = volume.map_err(say)?.id;
        for at in refs {
            let updated = self
                .sources
                .update(&self.all, &person, &volume, &settings, at);
            let updated = updated.await;
            updated.map_err(|why| format!("{name} can't be read at {at:?}: {why}"))?;
        }
        let agent = self.agent(owner, Can::Edit).await.map_err(say)?;
        Ok((agent, volume))
    }

    /// The volume of `session`, `owner`'s, as an agent that only reads it.
    async fn read_only(&self, owner: &Owner, session: &str) -> Result<(Caller, String), String> {
        let agent = self.agent(person(owner), Can::Read).await.map_err(say)?;
        let mark = Metadata::from([(SESSION, session)]);
        let volumes = self.all.list(&agent, mark).await.map_err(say)?;
        let volume = volumes.into_iter().find(|volume| volume.name == session);
        let volume = volume.ok_or_else(|| prompts::no_files(session))?.id;
        Ok((agent, volume))
    }

    /// An agent that `can` do what the person named `name` can.
    async fn agent(&self, name: String, can: Can) -> Result<Caller, Error> {
        let now = Time::now().0;
        let key = (name, can);
        let known = {
            let agents = self.agents.lock().unwrap_or_else(PoisonError::into_inner);
            agents.get(&key).cloned()
        };
        if let Some((agent, _)) = known.filter(|(_, ends)| *ends > now + RENEWED) {
            return Ok(agent);
        }
        let person = self.all.person(&key.0).await?;
        let ends = now + LASTS;
        let connect = Connect {
            name: "subs".into(),
            acts_as: person.clone(),
            person: None,
            can,
            reach: Reach::Everything,
            expires: Some(ends),
        };
        let made = self.all.connect(&Caller::Person(person), connect).await?;
        let agent = Caller::Agent(made.connection);
        let mut agents = self.agents.lock().unwrap_or_else(PoisonError::into_inner);
        agents.insert(key, (agent.clone(), ends));
        Ok(agent)
    }
}

/// The name volumes know `owner` by, no other's.
pub fn person(owner: &Owner) -> String {
    json!(["subs", owner.tenant, owner.id]).to_string()
}

/// The name volumes know the owner of `tenant`'s own by, no session's
/// owner's.
fn keeper(tenant: &str) -> String {
    json!(["subs.volumes", tenant]).to_string()
}

impl Session<'_> {
    /// Why the caller's model can't be sent an image or a PDF `answered` has.
    fn refuses(&self, answered: &CallToolResult) -> Option<String> {
        let config = self.config.as_ref()?;
        answered.content.iter().find_map(|block| {
            let (data, mime) = match block {
                ContentBlock::Image(image) => (&image.data, &*image.mime_type),
                ContentBlock::Resource(file) => match &file.resource {
                    ResourceContents::BlobResourceContents {
                        blob, mime_type, ..
                    } => (blob, mime_type.as_deref()?),
                    _ => return None,
                },
                _ => return None,
            };
            let bytes = STANDARD.decode(data).ok()?;
            config.refuses(&File {
                hash: "",
                mime,
                name: None,
                bytes: &bytes,
            })
        })
    }
}

#[async_trait]
impl Host for Session<'_> {
    async fn open(&self, name: Option<&str>, refs: &[&str]) -> Result<Opened, String> {
        let Session { files, run, config } = self;
        let reach = match name {
            Some(_) => Reached::of_call(&*files.catalog, run, config.as_ref()).await?,
            None => Reached::default(),
        };
        let (caller, volume) = match name {
            Some(name) if reach.volumes.iter().any(|volume| volume == name) => {
                files.volume(&run.owner.tenant, name, refs).await?
            }
            Some(name) if *name != *run.session => match session::owner(run, &reach, name).await? {
                Some(owner) => files.read_only(&owner, name).await?,
                None => return Err(prompts::no_volume(name, &reach.volumes)),
            },
            _ => {
                let agent = files.agent(person(&run.owner), Can::Manage).await;
                let agent = agent.map_err(say)?;
                let mark = Metadata::from([(SESSION, &*run.session)]);
                let own = files.all.find_or_create(&agent, &run.session, mark).await;
                (agent, own.map_err(say)?.id)
            }
        };
        let script = config.as_ref().is_some_and(|it| it.codemode.is_some());
        let limit = config.as_ref().and_then(Config::result_limit);
        let (lines, bytes) = match script {
            true => (None, SCRIPT_BYTES),
            false => (Some(LINES), limit.unwrap_or(BYTES).min(BYTES)),
        };
        Ok(Opened {
            all: files.all.clone(),
            caller,
            volume,
            metadata: Metadata::from([
                (SESSION, &*run.session),
                (BRANCH, &*run.call.branch.0),
                (CALL, &*run.call.id.0),
            ]),
            lines,
            bytes,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
struct Send {
    /// The volume the file is in. Your own files if left out.
    volume: Option<String>,
    /// The snapshot or branch to send it from: after an edit, the ref its result gave.
    r#ref: String,
    /// The file's path, such as reports/june.csv.
    path: String,
}

impl Asked<Session<'_>> for Send {
    const NAME: &str = FILE_SEND;
    const ABOUT: &str = "Send a file to the person, attached to the conversation. They can't \
        open your files themselves.";
    const READS: bool = true;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        let volume = self.volume.as_deref().filter(|name| !name.is_empty());
        (volume, vec![&self.r#ref])
    }

    async fn answer(self, _: &Session<'_>, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let (at, path) = (&self.r#ref, &self.path);
        let read = on.all.read(&on.caller, &on.volume, at, path).await?;
        let (entry, bytes) = (read.entry, read.bytes);
        let mime = entry.mime.clone().unwrap_or_else(|| {
            let mime = match entry.is_text() {
                true => "text/plain",
                false => "application/octet-stream",
            };
            mime.to_owned()
        });
        let file = ResourceContents::blob(STANDARD.encode(bytes), &entry.name);
        let theirs = Annotations::default().with_audience(vec![Role::User]);
        let file = EmbeddedResource::new(file.with_mime_type(mime)).with_annotations(theirs);
        Ok(vec![
            ContentBlock::text(format!("Sent {}.", entry.described(path))),
            ContentBlock::Resource(file),
        ])
    }
}

/// Files to keep, each a blob of the tenant's, in a snapshot of their own.
#[derive(Deserialize, JsonSchema)]
struct Save {
    files: Vec<Kept>,
}

#[derive(Deserialize, JsonSchema)]
struct Kept {
    path: String,
    blob: String,
    mime: String,
}

impl Asked<Session<'_>> for Save {
    const NAME: &str = FILE_SAVE;
    const ABOUT: &str = "Keep files.";
    const READS: bool = false;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (None, vec![MAIN])
    }

    async fn answer(self, host: &Session<'_>, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let (blobs, tenant) = (&*host.files.blobs, &host.run.owner.tenant);
        let mut changes = Vec::with_capacity(self.files.len());
        for Kept { path, blob, mime } in self.files {
            changes.push(Change::Write {
                path,
                bytes: stored(blobs, tenant, &blob).await?,
                mime: Some(mime),
            });
        }
        let metadata = on.metadata.clone();
        let changed = on
            .all
            .change(&on.caller, &on.volume, MAIN, changes, metadata);
        let said = saved(&None, &changed.await?).to_string();
        Ok(vec![ContentBlock::text(said)])
    }
}
