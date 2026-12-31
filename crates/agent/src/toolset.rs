use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::any;
use axum::{Extension, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use futures_util::future::join_all;
use rmcp::model::{
    Annotations, AudioContent, CallToolRequestParams, CallToolResponse, CallToolResult,
    ContentBlock, EmbeddedResource, ImageContent, Implementation, ListToolsResult,
    PaginatedRequestParams, ResourceContents, Role, ServerCapabilities, ServerInfo,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler};
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{Action, BranchName, CallId, Close, Event, Fork, NewCall, Outcome};
use substructure_host::{Blobs, Caller, Host, Owner, Run, Update};
use uuid::Uuid;

use crate::blob::{Kind, stored};
use crate::connections::{Named, Refused, named};
use crate::error::say;
use crate::{
    Catalog, Config, DEFAULT, FILES, MCP, McpExecutor, Part, SESSIONS, Tool, Toolset, check,
    prompts,
};
use crate::{files, session};

/// The branch calls are sent to.
const MAIN: &str = "main";

/// The servers and volumes an agent, or a toolset's client, reaches.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reach {
    /// Each MCP server, and whether with its destructive tools.
    pub servers: BTreeMap<String, bool>,
    pub volumes: Vec<String>,
    /// The owners whose sessions it can read.
    pub sessions: Vec<String>,
}

impl Reach {
    /// What `config` reaches: every tool of its own servers, its own
    /// volumes, and its toolsets.
    pub async fn of(catalog: &dyn Catalog, tenant: &str, config: &Config) -> Result<Self, String> {
        let mut reach = Self::from(Toolset {
            description: None,
            mcp: config.mcp.clone(),
            volumes: config.volumes.clone(),
            sessions: Vec::new(),
            allow_destructive: true,
        });
        for name in &config.toolsets {
            reach.add(toolset(catalog, tenant, name).await?);
        }
        Ok(reach)
    }

    /// What the call of `run` reaches: its toolset, if it names one, or
    /// else `config`, which it was made with.
    pub(crate) async fn of_call(
        catalog: &dyn Catalog,
        run: &Run,
        config: Option<&Config>,
    ) -> Result<Self, String> {
        let tenant = &run.owner.tenant;
        match (run.body["toolset"].as_str(), config) {
            (Some(name), _) => Ok(toolset(catalog, tenant, name).await?.into()),
            (None, Some(config)) => Self::of(catalog, tenant, config).await,
            (None, None) => Ok(Self::default()),
        }
    }

    /// Whether it has a tool of `server` with `annotations`. As MCP says, one
    /// that does not say it is safe is destructive.
    pub fn has(&self, server: &str, annotations: Option<&Value>) -> bool {
        let says = |hint: &str, value: bool| annotations.is_some_and(|it| it[hint] == value);
        let safe = says("readOnlyHint", true) || says("destructiveHint", false);
        self.servers.get(server).is_some_and(|all| *all || safe)
    }

    fn add(&mut self, toolset: Toolset) {
        for server in toolset.mcp {
            *self.servers.entry(server).or_default() |= toolset.allow_destructive;
        }
        self.sessions.extend(toolset.sessions);
        for volume in toolset.volumes {
            if !self.volumes.contains(&volume) {
                self.volumes.push(volume);
            }
        }
    }
}

impl From<Toolset> for Reach {
    fn from(toolset: Toolset) -> Self {
        let mut reach = Self::default();
        reach.add(toolset);
        reach
    }
}

async fn toolset(catalog: &dyn Catalog, tenant: &str, name: &str) -> Result<Toolset, String> {
    let toolset = catalog.toolset(tenant, name).await?;
    toolset.ok_or_else(|| format!("no toolset is named {name}"))
}

/// Serves toolsets to MCP clients. A tool call is a `mcp` call on the log of
/// the session its owner has for the toolset, sent with no model or worker.
pub struct Toolsets {
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    mcp: Arc<McpExecutor>,
}

/// Where the toolsets are served.
#[derive(Clone)]
struct Mounted {
    toolsets: Arc<Toolsets>,
    host: Arc<Host>,
    config: StreamableHttpServerConfig,
}

/// A toolset, for one request of `owner`'s.
#[derive(Clone)]
struct Server {
    toolsets: Arc<Toolsets>,
    host: Arc<Host>,
    owner: Owner,
    name: String,
    reach: Reach,
    about: String,
}

/// A tool a toolset has, under the name its client knows it by, with its
/// server, and its name there.
struct Offered {
    server: String,
    name: String,
    tool: rmcp::model::Tool,
}

impl Offered {
    /// `tool` of `server`, a server built in, under its own name.
    fn built_in(server: &str, tool: rmcp::model::Tool) -> Self {
        Self {
            server: server.into(),
            name: tool.name.to_string(),
            tool,
        }
    }

    /// `tool` of `server`, under a name no other server's has.
    fn of(server: &str, mut tool: rmcp::model::Tool) -> Self {
        let name = tool.name.to_string();
        tool.name = format!("{}{name}", prefix(server)).into();
        Self {
            server: server.into(),
            name,
            tool,
        }
    }
}

/// What the names of `server`'s tools start with in a toolset.
fn prefix(server: &str) -> String {
    format!("{server}_")
}

impl Toolsets {
    pub(crate) fn new(
        catalog: Arc<dyn Catalog>,
        blobs: Arc<dyn Blobs>,
        mcp: Arc<McpExecutor>,
    ) -> Self {
        Self {
            catalog,
            blobs,
            mcp,
        }
    }

    /// `/toolsets/{toolset}/mcp?owner=ID`, an MCP server of each toolset,
    /// whose calls run on `host`. A tenant names the owner, whose sign-ins it
    /// uses; an owner may name only itself. Unless `keyed`, it answers only
    /// at this machine's own names, so a web page can't reach it.
    pub fn router(self: &Arc<Self>, host: Arc<Host>, keyed: bool) -> Router {
        let config = StreamableHttpServerConfig::default().with_legacy_session_mode(false);
        let mounted = Mounted {
            toolsets: self.clone(),
            host,
            config: match keyed {
                true => config.disable_allowed_hosts(),
                false => config,
            },
        };
        Router::new()
            .route("/toolsets/{toolset}/mcp", any(serve))
            .with_state(mounted)
    }

    /// What a client is told of a toolset: its `description`, and those of
    /// `reach`'s servers and volumes.
    async fn about(
        &self,
        tenant: &str,
        description: Option<String>,
        reach: &Reach,
    ) -> Result<String, String> {
        let mut about = Vec::from_iter(description.map(|said| said.trim().to_owned()));
        for name in reach.servers.keys() {
            let server = self.catalog.mcp(tenant, name).await?;
            let said = server.and_then(|server| server.description);
            about.extend(said.map(|said| format!("{name}: {}", said.trim())));
        }
        let mut volumes = Vec::new();
        for name in &reach.volumes {
            let volume = self.catalog.volume(tenant, name).await?;
            volumes.push((name.clone(), volume.and_then(|volume| volume.description)));
        }
        if !volumes.is_empty() {
            about.push(prompts::volumes(&volumes));
        }
        Ok(about.join("\n\n"))
    }

    /// `parts` as MCP has them.
    async fn content(&self, tenant: &str, parts: Vec<Part>) -> Result<Vec<ContentBlock>, String> {
        let mut content = Vec::with_capacity(parts.len());
        for part in parts {
            content.push(match part {
                Part::Text {
                    blob: Some(hash), ..
                } => {
                    let bytes = stored(&*self.blobs, tenant, &hash).await?;
                    ContentBlock::text(String::from_utf8_lossy(&bytes))
                }
                Part::Text { text, .. } => ContentBlock::text(text),
                Part::Blob {
                    hash,
                    mime,
                    name,
                    shown,
                    ..
                } => {
                    let bytes = stored(&*self.blobs, tenant, &hash).await?;
                    file(name.unwrap_or(hash), mime, bytes, shown)
                }
                part => return Err(format!("a tool's result has {part:?}")),
            });
        }
        Ok(content)
    }
}

/// A file as MCP has it, for the person alone unless `shown`.
fn file(name: String, mime: String, bytes: Vec<u8>, shown: bool) -> ContentBlock {
    let person = || Annotations::default().with_audience(vec![Role::User]);
    let annotations = (!shown).then(person);
    if mime.starts_with("image/") {
        let mut image = ImageContent::new(STANDARD.encode(bytes), mime);
        image.annotations = annotations;
        return ContentBlock::Image(image);
    }
    if mime.starts_with("audio/") {
        let mut audio = AudioContent::new(STANDARD.encode(bytes), mime);
        audio.annotations = annotations;
        return ContentBlock::Audio(audio);
    }
    let resource = match String::from_utf8(bytes) {
        Ok(text) if Kind::of(&mime) == Some(Kind::Text) => ResourceContents::text(text, name),
        Ok(text) => ResourceContents::blob(STANDARD.encode(text), name),
        Err(error) => ResourceContents::blob(STANDARD.encode(error.as_bytes()), name),
    };
    let mut resource = EmbeddedResource::new(resource.with_mime_type(mime));
    resource.annotations = annotations;
    ContentBlock::Resource(resource)
}

async fn serve(
    State(mounted): State<Mounted>,
    Extension(caller): Extension<Caller>,
    Path(name): Path<String>,
    Query(owner): Query<Named>,
    request: Request,
) -> Result<Response, Refused> {
    let Mounted {
        toolsets,
        host,
        config,
    } = mounted;
    let owner = named(caller, owner)?;
    let unread = |error| (StatusCode::SERVICE_UNAVAILABLE, error);
    let toolset = toolsets.catalog.toolset(&owner.tenant, &name).await;
    let none = || (StatusCode::NOT_FOUND, format!("no toolset is named {name}"));
    let mut toolset = toolset.map_err(unread)?.ok_or_else(none)?;
    let description = toolset.description.take();
    let reach = Reach::from(toolset);
    let about = toolsets.about(&owner.tenant, description, &reach).await;
    let server = Server {
        about: about.map_err(unread)?,
        toolsets,
        host,
        owner,
        name,
        reach,
    };
    let sessions = Arc::new(NeverSessionManager::default());
    let service = StreamableHttpService::new(move || Ok(server.clone()), sessions, config);
    Ok(service.handle(request).await.map(Body::new))
}

impl Server {
    /// The tools it has now, or with `named`, those of the servers that can
    /// have a tool of that name. A server whose tools can't be listed is
    /// left out. Refused if two tools have one name.
    async fn tools(&self, named: Option<&str>) -> Result<Vec<Offered>, String> {
        let servers = self.reach.servers.keys();
        let servers =
            servers.filter(|server| named.is_none_or(|name| name.starts_with(&prefix(server))));
        let lists = servers.map(async |server| {
            let listed = self.toolsets.mcp.list(&self.owner, server).await;
            (server, listed)
        });
        let mut offered = Vec::new();
        for (server, listed) in join_all(lists).await {
            let mut listed = match listed {
                Ok(listed) => listed,
                Err(failed) => {
                    let (toolset, error) = (&self.name, failed.message);
                    tracing::warn!(%error, toolset, "left out a server");
                    continue;
                }
            };
            let listed = listed["tools"].as_array_mut().map(std::mem::take);
            for tool in listed.unwrap_or_default() {
                if self.reach.has(server, tool.get("annotations")) {
                    let mut tool = rmcp::model::Tool::deserialize(tool).map_err(say)?;
                    // The log keeps a result's content, not its structure.
                    tool.output_schema = None;
                    offered.push(Offered::of(server, tool));
                }
            }
        }
        let sessions = !self.reach.sessions.is_empty();
        if sessions || !self.reach.volumes.is_empty() {
            let reading = files::reading(&self.reach.volumes, sessions).into_iter();
            offered.extend(reading.map(|tool| Offered::built_in(FILES, tool)));
        }
        if sessions {
            offered.push(Offered::built_in(SESSIONS, session::listed()));
        }
        let mut names = HashSet::new();
        if let Some(twice) = offered.iter().find(|it| !names.insert(&it.tool.name)) {
            let (toolset, name) = (&self.name, &twice.tool.name);
            return Err(format!("toolset {toolset} has two tools named {name}"));
        }
        Ok(offered)
    }

    /// Runs the tool call that `body` is, on the session its owner has for the
    /// toolset, and gives what it closed with; or cancels it once `cancelled`.
    async fn run(
        &self,
        body: Value,
        cancelled: impl Future<Output = ()>,
    ) -> Result<(Outcome, Option<Value>), String> {
        let (host, owner) = (&self.host, &self.owner);
        let session = format!("toolset:{}:{}:{}", owner.tenant, self.name, owner.id);
        host.own(&session, owner).await.map_err(say)?;
        if host.owner(&session).await.map_err(say)?.as_ref() != Some(owner) {
            return Err(format!("session {session} is another owner's"));
        }
        let fork = Fork {
            branch: BranchName(MAIN.into()),
            tip: None,
            worker: DEFAULT.into(),
        };
        host.act(&session, Action::Fork(fork)).await.map_err(say)?;
        let head = host.head(&session).await.map_err(say)?;
        let mut updates = host.subscribe(&session, head).await.map_err(say)?;
        let id = CallId(Uuid::new_v4().to_string());
        let call = NewCall {
            id: id.clone(),
            kind: MCP.into(),
            branch: BranchName(MAIN.into()),
            from: None,
            trace: None,
            body,
            deadline: None,
        };
        host.act(&session, Action::Send(call)).await.map_err(say)?;
        let closed = async {
            while let Some(update) = updates.next().await {
                if let Update::Event { event, .. } = update
                    && let Event::CallClosed {
                        call,
                        outcome,
                        body,
                        ..
                    } = *event
                    && call.id == id
                {
                    return Ok((outcome, body));
                }
            }
            Err("lost sight of the call".to_owned())
        };
        tokio::select! {
            closed = closed => closed,
            () = cancelled => {
                let cancel = Close::new(id.clone(), Outcome::Cancelled);
                host.act(&session, Action::Close(cancel)).await.map_err(say)?;
                Ok((Outcome::Cancelled, None))
            }
        }
    }

    async fn call(
        &self,
        asked: CallToolRequestParams,
        offered: Offered,
        cancelled: impl Future<Output = ()>,
    ) -> Result<CallToolResult, String> {
        let Offered { server, name, tool } = offered;
        let arguments = Value::Object(asked.arguments.unwrap_or_default());
        let schema = Value::Object((*tool.input_schema).clone());
        check(&Tool::new(&tool.name, "", schema, MCP), &arguments)?;
        let body = json!({
            "toolset": self.name,
            "server": server,
            "name": name,
            "arguments": arguments,
        });
        let (outcome, body) = self.run(body, cancelled).await?;
        let body = body.unwrap_or_default();
        let content = match Vec::<Part>::deserialize(&body) {
            Ok(parts) => self.toolsets.content(&self.owner.tenant, parts).await?,
            Err(_) => {
                let why = body["message"].as_str();
                return Err(why.map_or_else(|| format!("the call {outcome:?}"), str::to_owned));
            }
        };
        Ok(match outcome {
            Outcome::Ok => CallToolResult::success(content),
            _ => CallToolResult::error(content),
        })
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerInfo {
        let info = ServerInfo::new(ServerCapabilities::builder().enable_tools().build());
        let name = Implementation::new(&self.name, env!("CARGO_PKG_VERSION"));
        let info = info.with_server_info(name);
        match self.about.is_empty() {
            true => info,
            false => info.with_instructions(&self.about),
        }
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let offered = self.tools(None).await.map_err(internal)?;
        let tools = offered.into_iter().map(|offered| offered.tool);
        Ok(ListToolsResult::with_all_items(tools.collect()))
    }

    async fn call_tool(
        &self,
        asked: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let offered = self.tools(Some(&asked.name)).await;
        let mut offered = offered.map_err(internal)?.into_iter();
        let offered = offered.find(|offered| offered.tool.name == asked.name);
        let none = || ErrorData::invalid_params(prompts::no_tool(&asked.name), None);
        let offered = offered.ok_or_else(none)?;
        let called = self.call(asked, offered, context.ct.cancelled()).await;
        let failed = |why| CallToolResult::error(vec![ContentBlock::text(why)]);
        Ok(called.unwrap_or_else(failed).into())
    }
}

fn internal(error: String) -> ErrorData {
    ErrorData::internal_error(error, None)
}
