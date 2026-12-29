use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use rmcp::model::{
    Annotations, AudioContent, CallToolRequestParams, CallToolResult, ClientInfo, ContentBlock,
    ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability, EmbeddedResource,
    ImageContent, ProtocolVersion, ResourceContents, Role, SubscriptionFilter,
    UrlElicitationCapability,
};
use rmcp::service::{
    ClientInitializeError, ClientLifecycleMode, ClientServiceExt, RequestContext, RoleClient,
    RunningService,
};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::transport::{AuthClient, DynamicTransportError, StreamableHttpClientTransport};
use rmcp::{ClientHandler, ErrorData, ServiceError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use substructure::{Action, CallId, Close, Command, Outcome};
use substructure_host::{Blobs, Executor, Owner, Run};
use tokio::time::timeout;

use crate::error::say;
use crate::files::Files;
use crate::{Catalog, FILES, McpServer, Part, SESSIONS, SignIns, Tool, close_with_parts, session};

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
/// without, and drops it on `tools/list_changed`. When a server can't be
/// listed again, its last list is used, with a warning, unless it refused
/// the token. An MCP error
/// closes the call with `{message, mcp: {code, data}}`, as the server sent
/// them. It says it takes URL elicitation, so a server can fail a call
/// with a URL a person must visit, but cancels each one asked during a
/// call: no one is there to be shown it.
///
/// A server whose settings give no `authorization` is reached with the
/// token of the session owner's sign-in through `sign_ins`, if it has one,
/// on a connection of the owner's own, and the sign-in is kept as failed
/// if the token can't be refreshed or the server refuses it. When the
/// server says it needs more scopes, the sign-in keeps them as wanted.
///
/// The servers named [`FILES`], which is `files`, and [`SESSIONS`] are in
/// this process.
pub struct McpExecutor {
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
    sign_ins: Option<Arc<SignIns>>,
    files: Files,
    servers: Mutex<HashMap<Key, Arc<Server>>>,
}

/// Whose a connection is: a tenant, the owner whose sign-in it uses, if
/// one, and the server's name.
type Key = (String, Option<String>, String);

/// A connection to a server: the tenant's, or with `auth`, the client of
/// an owner's sign-in made at `connected_at`.
struct Server {
    settings: McpServer,
    connected_at: Option<u64>,
    auth: Option<AuthClient<reqwest::Client>>,
    session: Mutex<Arc<Session>>,
    /// Its last list.
    listed: Mutex<Option<Listed>>,
}

/// A server's tools and `instructions`.
type Listed = (Vec<rmcp::model::Tool>, Option<String>);

type Session = RunningService<RoleClient, Client>;

/// Why a call to a server failed: what to say, an MCP error's `{code,
/// data}`, as the server sent them, and whether the server refused the
/// token, or wanted more scopes.
pub(crate) struct Failed {
    pub(crate) message: String,
    mcp: Option<Value>,
    refused: Option<Refused>,
}

enum Refused {
    Token,
    Scope(String),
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
        Self {
            message,
            mcp: None,
            refused: None,
        }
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
        let refused = match &error {
            ServiceError::TransportSend(sent) => refused(sent),
            _ => None,
        };
        Self {
            message: say(error),
            mcp,
            refused,
        }
    }
}

impl From<ClientInitializeError> for Failed {
    fn from(error: ClientInitializeError) -> Self {
        let refused = match &error {
            ClientInitializeError::TransportError { error, .. } => refused(error),
            _ => None,
        };
        Self {
            refused,
            ..Failed::from(say(error))
        }
    }
}

/// What a server's refusal to take a message says of the sign-in.
fn refused(sent: &DynamicTransportError) -> Option<Refused> {
    match sent.error.downcast_ref() {
        Some(StreamableHttpError::<reqwest::Error>::AuthRequired(_)) => Some(Refused::Token),
        Some(StreamableHttpError::<reqwest::Error>::InsufficientScope(scope)) => {
            scope.required_scope.clone().map(Refused::Scope)
        }
        _ => None,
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
    pub fn new(
        catalog: Arc<dyn Catalog>,
        blobs: Arc<dyn Blobs>,
        max_text_part: u64,
        sign_ins: Option<Arc<SignIns>>,
        files: Files,
    ) -> Self {
        Self {
            catalog,
            blobs,
            max_text_part,
            sign_ins,
            files,
            servers: Mutex::default(),
        }
    }

    /// `owner`'s server `name`'s tools, with what it and its settings say
    /// of it.
    pub(crate) async fn list(&self, owner: &Owner, name: &str) -> Result<Value, Failed> {
        let server = self.server(owner, name).await?;
        let wait = server.settings.timeout;
        let listed = server.ask(|session| async move {
            let tools = timeout(wait, session.list_all_tools()).await;
            let tools = tools.map_err(|_| ServiceError::Timeout { timeout: wait })??;
            let said = session
                .peer_info()
                .and_then(|info| info.instructions.clone());
            Ok((tools, said))
        });
        let listed = self.kept(owner, name, &server.auth, listed.await).await;
        let (tools, instructions) = server.last(listed).map_err(|failed| Failed {
            message: format!("server {name}: {}", failed.message),
            ..failed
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

    /// `owner`'s server `name`, connected with its settings in the
    /// catalog, and the owner's sign-in if it has one; refused if that
    /// can no longer be used.
    async fn server(&self, owner: &Owner, name: &str) -> Result<Arc<Server>, Failed> {
        let settings = self.catalog.mcp(&owner.tenant, name).await?;
        let settings = settings.ok_or_else(|| format!("no mcp server is named {name}"))?;
        let sign_ins = self.sign_ins.as_ref().filter(|_| !settings.keyed());
        let connected_at = match sign_ins {
            Some(sign_ins) => sign_ins.connected(owner, name).await?,
            None => None,
        };
        let key = |whose: Option<&String>| (owner.tenant.clone(), whose.cloned(), name.to_owned());
        let kept = {
            let mut servers = self.servers.lock().unwrap_or_else(PoisonError::into_inner);
            if connected_at.is_none() {
                servers.remove(&key(Some(&owner.id)));
            }
            servers.get(&key(connected_at.map(|_| &owner.id))).cloned()
        };
        let kept = kept
            .filter(|server| server.settings == settings && server.connected_at == connected_at);
        let failed = |failed: Failed| Failed {
            message: format!("server {name}: {}", failed.message),
            ..failed
        };
        let auth = match (kept.as_ref(), sign_ins, connected_at) {
            (Some(kept), ..) => kept.auth.clone(),
            (None, Some(sign_ins), Some(_)) => {
                let client = sign_ins.client(owner, name, &settings);
                let client = timeout(settings.timeout, client).await.map_err(say)?;
                Some(client.map_err(|reason| failed(reason.into()))?)
            }
            _ => None,
        };
        if let (Some(sign_ins), Some(auth)) = (sign_ins, &auth) {
            sign_ins.fresh(owner, name, auth).await?;
        }
        if let Some(server) = kept {
            return Ok(server);
        }
        let session = open(&settings, auth.clone()).await;
        let session = self
            .kept(owner, name, &auth, session)
            .await
            .map_err(failed)?;
        let server = Arc::new(Server {
            settings,
            connected_at,
            auth,
            session: Mutex::new(Arc::new(session)),
            listed: Mutex::default(),
        });
        let mut servers = self.servers.lock().unwrap_or_else(PoisonError::into_inner);
        servers.insert(key(connected_at.map(|_| &owner.id)), server.clone());
        Ok(server)
    }

    /// The call's outcome and parts.
    async fn call_tool(&self, run: &Run) -> Result<(Outcome, Vec<Part>), Failed> {
        let (owner, body) = (&run.owner, &run.body);
        let name = body["name"].as_str().unwrap_or_default();
        let Some(server_name) = body["server"].as_str() else {
            return Err(format!("no server offers {name}").into());
        };
        let arguments = body["arguments"].as_object().cloned();
        let result = match server_name {
            FILES => {
                let arguments = arguments.unwrap_or_default();
                self.files.call(run, name, arguments).await?
            }
            SESSIONS => {
                let arguments = arguments.unwrap_or_default();
                session::call(run, &*self.catalog, &*self.blobs, name, arguments).await?
            }
            server_name => {
                let mut params = CallToolRequestParams::new(name.to_owned());
                params.arguments = arguments;
                let server = self.server(owner, server_name).await?;
                let call = |session: Arc<Session>| {
                    let params = params.clone();
                    async move { session.call_tool(params).await }
                };
                let result = server.ask(call).await;
                self.kept(owner, server_name, &server.auth, result).await?
            }
        };
        let outcome = match result.is_error {
            Some(true) => Outcome::Error,
            _ => Outcome::Ok,
        };
        Ok((outcome, self.parts(&owner.tenant, result).await?))
    }

    /// `result`, once what a refusal of a message sent with `auth`,
    /// `owner`'s sign-in to server `name`, says of it is kept.
    async fn kept<T>(
        &self,
        owner: &Owner,
        name: &str,
        auth: &Option<AuthClient<reqwest::Client>>,
        result: Result<T, Failed>,
    ) -> Result<T, Failed> {
        let refused = result
            .as_ref()
            .err()
            .and_then(|failed| failed.refused.as_ref());
        if let (Some(sign_ins), Some(_), Some(refused)) = (&self.sign_ins, auth, refused) {
            match refused {
                Refused::Token => sign_ins.failed(owner, name, "token_rejected").await,
                Refused::Scope(scope) => sign_ins.want(owner, name, scope).await,
            }
        }
        result
    }

    /// Text, and files put in `tenant`'s blobs with their types, shown
    /// unless only for the person. What is neither is its JSON, as the
    /// server sent it.
    async fn parts(&self, tenant: &str, result: CallToolResult) -> Result<Vec<Part>, String> {
        let mut parts = Vec::new();
        for block in result.content {
            parts.push(match block {
                ContentBlock::Text(text) => Part::text(text.text),
                ContentBlock::Image(ImageContent {
                    data,
                    mime_type,
                    annotations,
                    ..
                })
                | ContentBlock::Audio(AudioContent {
                    data,
                    mime_type,
                    annotations,
                    ..
                }) => {
                    let shown = for_model(&annotations);
                    self.blob(tenant, decode(&data)?, mime_type, None, shown)
                        .await?
                }
                ContentBlock::Resource(EmbeddedResource {
                    resource,
                    annotations,
                    ..
                }) => match resource {
                    ResourceContents::TextResourceContents {
                        uri,
                        mime_type,
                        text,
                        ..
                    } => {
                        let mime = mime_type.unwrap_or_else(|| "text/plain".into());
                        let shown = for_model(&annotations);
                        self.blob(tenant, text.into_bytes(), mime, file_name(&uri), shown)
                            .await?
                    }
                    ResourceContents::BlobResourceContents {
                        uri,
                        mime_type,
                        blob,
                        ..
                    } => {
                        let mime = mime_type.unwrap_or_else(|| "application/octet-stream".into());
                        let shown = for_model(&annotations);
                        self.blob(tenant, decode(&blob)?, mime, file_name(&uri), shown)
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
        shown: bool,
    ) -> Result<Part, String> {
        let blob = self.blobs.put(tenant, bytes).await.map_err(say)?;
        Ok(Part::Blob {
            hash: blob.hash,
            size: blob.size,
            mime,
            name,
            shown,
        })
    }
}

#[async_trait]
impl Executor for McpExecutor {
    async fn run(&self, run: Run) -> Command {
        let (blobs, owner, max) = (&*self.blobs, &run.owner, self.max_text_part);
        let (tenant, id, body) = (&owner.tenant, run.call.id.clone(), &run.body);
        let server = body["server"].as_str().unwrap_or_default();
        let close = match body.get("method").map(|method| method.as_str()) {
            Some(Some(TOOLS_LIST)) => match self.list(owner, server).await {
                Ok(listed) => Close {
                    body: Some(listed),
                    ..Close::new(id, Outcome::Ok)
                },
                Err(failed) => failed.close(id),
            },
            Some(_) => Close::failed(id, format!("an mcp call's method is {TOOLS_LIST}"), None),
            None => match self.call_tool(&run).await {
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

    /// `listed`, kept as its last list, or if it failed, the last one, unless
    /// the server refused the token.
    fn last(&self, listed: Result<Listed, Failed>) -> Result<Listed, Failed> {
        let mut last = self.listed.lock().unwrap_or_else(PoisonError::into_inner);
        match (listed, &*last) {
            (Ok(listed), _) => Ok(last.insert(listed).clone()),
            (Err(failed), Some(last)) if failed.refused.is_none() => {
                let (url, error) = (&self.settings.url, failed.message);
                tracing::warn!(%error, %url, "used a server's last list");
                Ok(last.clone())
            }
            (Err(failed), _) => Err(failed),
        }
    }

    async fn reopen(&self) -> Result<Arc<Session>, Failed> {
        let session = Arc::new(open(&self.settings, self.auth.clone()).await?);
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = session.clone();
        Ok(session)
    }
}

/// The client MCP servers are reached with. It follows no redirect, so a
/// token goes only to its server's URL.
pub fn http() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(Policy::none())
        .build()
}

/// A session with the server of `settings`, through `auth` if given.
async fn open(
    settings: &McpServer,
    auth: Option<AuthClient<reqwest::Client>>,
) -> Result<Session, Failed> {
    let mut headers = HashMap::new();
    for (name, value) in &settings.headers.0 {
        let name = HeaderName::try_from(name);
        let value = HeaderValue::try_from(value);
        let (Ok(name), Ok(mut value)) = (name, value) else {
            return Err(Failed::from("its headers are not valid".to_owned()));
        };
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    let config = StreamableHttpClientTransportConfig::with_uri(settings.url.as_str())
        .custom_headers(headers);
    match auth {
        Some(auth) => serve(auth, config, settings).await,
        None => serve(http().map_err(say)?, config, settings).await,
    }
}

async fn serve<C: StreamableHttpClient + Send + Sync + 'static>(
    client: C,
    config: StreamableHttpClientTransportConfig,
    settings: &McpServer,
) -> Result<Session, Failed> {
    let transport = StreamableHttpClientTransport::with_client(client, config);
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
    let session = session?;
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
    let tools = tools.into_iter().enumerate().map(|(at, tool)| {
        let description = tool.description.unwrap_or_default();
        let schema = Value::Object((*tool.input_schema).clone());
        Tool {
            server: Some(server.to_owned()),
            annotations: listed["tools"][at].get("annotations").cloned(),
            ..Tool::new(&tool.name, description, schema, MCP)
        }
    });
    Ok(tools.collect())
}

/// The names of the servers built in.
pub const BUILT_IN_SERVERS: [&str; 2] = [FILES, SESSIONS];

/// Not said to be for the person alone.
fn for_model(annotations: &Option<Annotations>) -> bool {
    let audience = annotations.as_ref().and_then(|it| it.audience.as_ref());
    audience.is_none_or(|audience| audience.is_empty() || audience.contains(&Role::Assistant))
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
