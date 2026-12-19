use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use rmcp::model::{
    AudioContent, CallToolRequestParams, CallToolResult, ClientInfo, ContentBlock,
    ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability, ImageContent,
    ProtocolVersion, ResourceContents, SubscriptionFilter, UrlElicitationCapability,
};
use rmcp::service::{
    ClientLifecycleMode, ClientServiceExt, RequestContext, RoleClient, RunningService,
};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, ErrorData, ServiceError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use substructure::{Action, CallId, Close, Command, Outcome};
use tokio::time::timeout;

use crate::error::say;
use crate::{Catalog, McpServer, Part, Tool, close_with_parts};

/// Runs MCP tools, and lists them.
pub const MCP: &str = "mcp";

/// The MCP method a call of kind `mcp` may name.
pub const TOOLS_LIST: &str = "tools/list";

const PREFERRED: ProtocolVersion = ProtocolVersion::V_2026_07_28;
const LEGACY: ProtocolVersion = ProtocolVersion::V_2025_11_25;

/// Runs `mcp` calls on the MCP server each names, of the session's tenant:
/// a tool call, `{server, name, arguments}`, sent as `tools/call`, closes
/// with all its result's parts, each file and each text over
/// `max_text_part` bytes put in `blobs`; and `{server, method:
/// "tools/list"}` closes with every page of the list, in MCP's shape, with
/// the server's `instructions` and its settings' `description`. It
/// connects to a tenant's server when it is first used, and again when its
/// settings in the catalog change. It lists through the connection's
/// cache, which keeps a list for the `ttlMs` the server sent with it, none
/// without, and drops it on `tools/list_changed`. A list past its TTL that
/// can't be listed again is used as it was, with a warning. An MCP error
/// closes the call with `{message, mcp: {code, data}}`, as the server sent
/// them. It says it takes URL elicitation, so a server can fail a call
/// with a URL a person must visit, but cancels each one asked during a
/// call: no one is there to be shown it.
pub struct McpExecutor {
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
    servers: Mutex<HashMap<(String, String), Arc<Server>>>,
}

struct Server {
    settings: McpServer,
    session: Mutex<Arc<Session>>,
}

type Session = RunningService<RoleClient, Client>;

/// Why a call to a server failed: what to say, and an MCP error's
/// `{code, data}`, as the server sent them.
struct Failed {
    message: String,
    mcp: Option<Value>,
}

impl Failed {
    fn close(self, id: CallId) -> Close {
        let mut close = Close::failed(id, self.message, None);
        if let (Some(mcp), Some(body)) = (self.mcp, close.body.as_mut()) {
            body["mcp"] = mcp;
        }
        close
    }
}

impl From<String> for Failed {
    fn from(message: String) -> Self {
        Self { message, mcp: None }
    }
}

impl From<ServiceError> for Failed {
    fn from(error: ServiceError) -> Self {
        let mcp = match &error {
            ServiceError::McpError(ErrorData { code, data, .. }) => {
                let mut mcp = json!({ "code": code.0 });
                if let Some(data) = data {
                    mcp["data"] = data.clone();
                }
                Some(mcp)
            }
            _ => None,
        };
        Self {
            message: say(error),
            mcp,
        }
    }
}

/// Subs as an MCP client.
#[derive(Clone)]
struct Client(ClientInfo);

impl ClientHandler for Client {
    fn get_info(&self) -> ClientInfo {
        self.0.clone()
    }

    async fn create_elicitation(
        &self,
        _: ElicitRequestParams,
        _: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        Ok(ElicitResult::new(ElicitationAction::Cancel))
    }
}

impl McpExecutor {
    pub fn new(catalog: Arc<dyn Catalog>, blobs: Arc<dyn Blobs>, max_text_part: u64) -> Self {
        Self {
            catalog,
            blobs,
            max_text_part,
            servers: Mutex::default(),
        }
    }

    /// `tenant`'s server `name`'s tools, with what it and its settings say
    /// of it.
    async fn list(&self, tenant: &str, name: &str) -> Result<Value, Failed> {
        let server = self.server(tenant, name).await?;
        let wait = server.settings.timeout;
        let listed = server.ask(|session| async move {
            let tools = timeout(wait, session.list_all_tools()).await;
            let tools = tools.map_err(|_| ServiceError::Timeout { timeout: wait })??;
            let said = session
                .peer_info()
                .and_then(|info| info.instructions.clone());
            Ok((tools, said))
        });
        let (tools, instructions) = listed.await.map_err(|Failed { message, mcp }| Failed {
            message: format!("server {name}: {message}"),
            mcp,
        })?;
        let mut listed = json!({ "tools": tools });
        if let Some(instructions) = instructions {
            listed["instructions"] = json!(instructions);
        }
        if let Some(description) = &server.settings.description {
            listed["description"] = json!(description);
        }
        Ok(listed)
    }

    /// `tenant`'s server `name`, connected with its settings in the catalog.
    async fn server(&self, tenant: &str, name: &str) -> Result<Arc<Server>, String> {
        let settings = self.catalog.mcp(tenant, name).await?;
        let settings = settings.ok_or_else(|| format!("no mcp server is named {name}"))?;
        let key = (tenant.to_owned(), name.to_owned());
        let kept = self
            .servers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned();
        if let Some(server) = kept.filter(|server| server.settings == settings) {
            return Ok(server);
        }
        let session = open(&settings).await;
        let session = session.map_err(|reason| format!("server {name}: {reason}"))?;
        let server = Arc::new(Server {
            settings,
            session: Mutex::new(Arc::new(session)),
        });
        let mut servers = self.servers.lock().unwrap_or_else(PoisonError::into_inner);
        servers.insert(key, server.clone());
        Ok(server)
    }

    /// The call's outcome and parts.
    async fn call_tool(&self, tenant: &str, body: &Value) -> Result<(Outcome, Vec<Part>), Failed> {
        let name = body["name"].as_str().unwrap_or_default();
        let Some(server) = body["server"].as_str() else {
            return Err(format!("no server offers {name}").into());
        };
        let mut params = CallToolRequestParams::new(name.to_owned());
        params.arguments = body["arguments"].as_object().cloned();
        let server = self.server(tenant, server).await?;
        let call = |session: Arc<Session>| {
            let params = params.clone();
            async move { session.call_tool(params).await }
        };
        let result = server.ask(call).await?;
        let outcome = match result.is_error {
            Some(true) => Outcome::Error,
            _ => Outcome::Ok,
        };
        Ok((outcome, self.parts(tenant, result).await?))
    }

    /// Text, and files put in `tenant`'s blobs with their types. What is
    /// neither is its JSON, as the server sent it.
    async fn parts(&self, tenant: &str, result: CallToolResult) -> Result<Vec<Part>, String> {
        let mut parts = Vec::new();
        for block in result.content {
            parts.push(match block {
                ContentBlock::Text(text) => Part::text(text.text),
                ContentBlock::Image(ImageContent {
                    data, mime_type, ..
                })
                | ContentBlock::Audio(AudioContent {
                    data, mime_type, ..
                }) => self.blob(tenant, decode(&data)?, mime_type, None).await?,
                ContentBlock::Resource(resource) => match resource.resource {
                    ResourceContents::TextResourceContents {
                        uri,
                        mime_type,
                        text,
                        ..
                    } => {
                        let mime = mime_type.unwrap_or_else(|| "text/plain".into());
                        self.blob(tenant, text.into_bytes(), mime, file_name(&uri))
                            .await?
                    }
                    ResourceContents::BlobResourceContents {
                        uri,
                        mime_type,
                        blob,
                        ..
                    } => {
                        let mime = mime_type.unwrap_or_else(|| "application/octet-stream".into());
                        self.blob(tenant, decode(&blob)?, mime, file_name(&uri))
                            .await?
                    }
                    other => json_text(&other)?,
                },
                other => json_text(&other)?,
            });
        }
        Ok(parts)
    }

    async fn blob(
        &self,
        tenant: &str,
        bytes: Vec<u8>,
        mime: String,
        name: Option<String>,
    ) -> Result<Part, String> {
        let blob = self.blobs.put(tenant, bytes).await.map_err(say)?;
        Ok(Part::Blob {
            hash: blob.hash,
            size: blob.size,
            mime,
            name,
            shown: true,
        })
    }
}

#[async_trait]
impl Executor for McpExecutor {
    async fn run(&self, run: Run) -> Command {
        let (blobs, tenant, max) = (&*self.blobs, &run.owner.tenant, self.max_text_part);
        let (id, body) = (run.call.id, &run.body);
        let server = body["server"].as_str().unwrap_or_default();
        let close = match body.get("method").map(|method| method.as_str()) {
            Some(Some(TOOLS_LIST)) => match self.list(tenant, server).await {
                Ok(listed) => Close {
                    body: Some(listed),
                    ..Close::new(id, Outcome::Ok)
                },
                Err(failed) => failed.close(id),
            },
            Some(_) => Close::failed(id, format!("an mcp call's method is {TOOLS_LIST}"), None),
            None => match self.call_tool(tenant, body).await {
                Ok((outcome, parts)) => {
                    close_with_parts(blobs, tenant, max, id, outcome, parts).await
                }
                Err(failed) => failed.close(id),
            },
        };
        Command::Act(Action::Close(close))
    }
}

impl Server {
    fn session(&self) -> Arc<Session> {
        let session = self.session.lock();
        session.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// `ask` of the session, or of a new one once the connection drops: a
    /// dropped session still serves a stale list.
    async fn ask<T, F>(&self, ask: impl Fn(Arc<Session>) -> F) -> Result<T, Failed>
    where
        F: Future<Output = Result<T, ServiceError>>,
    {
        let mut session = self.session();
        if session.is_transport_closed()
            && let Ok(opened) = self.reopen().await
        {
            session = opened;
        }
        match ask(session).await {
            Err(ServiceError::TransportClosed | ServiceError::TransportSend(_)) => {
                Ok(ask(self.reopen().await?).await?)
            }
            result => Ok(result?),
        }
    }

    async fn reopen(&self) -> Result<Arc<Session>, String> {
        let session = Arc::new(open(&self.settings).await?);
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = session.clone();
        Ok(session)
    }
}

async fn open(settings: &McpServer) -> Result<Session, String> {
    let mut headers = HashMap::new();
    for (name, value) in &settings.headers.0 {
        let name = HeaderName::try_from(name);
        let value = HeaderValue::try_from(value);
        let (Ok(name), Ok(mut value)) = (name, value) else {
            return Err("its headers are not valid".into());
        };
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    let config = StreamableHttpClientTransportConfig::with_uri(settings.url.as_str())
        .custom_headers(headers);
    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(Policy::none())
        .build();
    let transport = StreamableHttpClientTransport::with_client(http.map_err(say)?, config);
    let lifecycle = ClientLifecycleMode::Auto {
        preferred_versions: vec![PREFERRED, LEGACY],
        legacy_version: Some(LEGACY),
    };
    let mut info = ClientInfo::default();
    let mut elicitation = ElicitationCapability::new();
    elicitation.url = Some(UrlElicitationCapability::new());
    info.capabilities.elicitation = Some(elicitation);
    let session = Client(info).serve_with_lifecycle(transport, lifecycle);
    let session = timeout(settings.timeout, session).await.map_err(say)?;
    let session = session.map_err(say)?;
    let info = session.peer_info();
    if info.and_then(|info| info.capabilities.tools.as_ref()?.list_changed) == Some(true) {
        let changes = SubscriptionFilter::builder().tools_list_changed().build();
        if let Ok(Ok(mut changes)) = timeout(settings.timeout, session.listen(changes)).await {
            // The connection drops its cached list as each change comes.
            tokio::spawn(async move { while let Ok(Some(_)) = changes.next().await {} });
        }
    }
    Ok(session)
}

/// The tools of server `server` in `listed`, a `tools/list` result.
pub fn mcp_tools(server: &str, listed: &Value) -> Result<Vec<Tool>, String> {
    let tools = Vec::<rmcp::model::Tool>::deserialize(&listed["tools"]);
    let tools = tools.map_err(|error| format!("server {server}'s tools: {error}"))?;
    let tools = tools.into_iter().map(|tool| {
        let description = tool.description.unwrap_or_default();
        let schema = Value::Object((*tool.input_schema).clone());
        Tool {
            server: Some(server.to_owned()),
            ..Tool::new(&tool.name, description, schema, MCP)
        }
    });
    Ok(tools.collect())
}

fn json_text(value: &impl Serialize) -> Result<Part, String> {
    let text = serde_json::to_string(value).map_err(say)?;
    Ok(Part::text(text))
}

fn decode(base64: &str) -> Result<Vec<u8>, String> {
    STANDARD.decode(base64).map_err(say)
}

fn file_name(uri: &str) -> Option<String> {
    let name = uri.rsplit('/').next().filter(|name| !name.is_empty());
    name.map(str::to_owned)
}
