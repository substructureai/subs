use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use rmcp::ServiceError;
use rmcp::model::{
    AudioContent, CallToolRequestParams, CallToolResult, ClientInfo, ContentBlock, ImageContent,
    ProtocolVersion, ResourceContents,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde::Serialize;
use serde_json::Value;
use substructure::{Action, Close, Command, Outcome};
use tokio::time::timeout;

use crate::error::say;
use crate::{Catalog, McpServer, Part, Tool, close_with_parts};

/// Runs MCP tools.
pub const MCP: &str = "mcp";

const PREFERRED: ProtocolVersion = ProtocolVersion::V_2026_07_28;
const LEGACY: ProtocolVersion = ProtocolVersion::V_2025_11_25;

/// Runs `mcp` calls on the MCP server each names. It connects to a server
/// when it is first used, and again when its settings in the catalog
/// change. A result closes with all its parts, each file and each text over
/// `max_text_part` bytes put in `blobs`.
pub struct McpExecutor {
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
    servers: Mutex<HashMap<String, Arc<Server>>>,
}

struct Server {
    settings: McpServer,
    session: Mutex<Arc<Session>>,
    /// Its tools, as listed when it connected.
    tools: Vec<Tool>,
    /// What it said of itself when it connected.
    instructions: Option<String>,
}

type Session = RunningService<RoleClient, ClientInfo>;

impl McpExecutor {
    pub fn new(catalog: Arc<dyn Catalog>, blobs: Arc<dyn Blobs>, max_text_part: u64) -> Self {
        Self {
            catalog,
            blobs,
            max_text_part,
            servers: Mutex::default(),
        }
    }

    /// Server `name`'s settings in the catalog, its tools, and what it said
    /// of itself.
    pub async fn listed(
        &self,
        name: &str,
    ) -> Result<(McpServer, Vec<Tool>, Option<String>), String> {
        let server = self.server(name).await?;
        let (settings, tools) = (server.settings.clone(), server.tools.clone());
        Ok((settings, tools, server.instructions.clone()))
    }

    /// Server `name`, connected with its settings in the catalog.
    async fn server(&self, name: &str) -> Result<Arc<Server>, String> {
        let settings = self.catalog.mcp(name).await?;
        let settings = settings.ok_or_else(|| format!("no mcp server is named {name}"))?;
        let kept = self
            .servers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned();
        if let Some(server) = kept.filter(|server| server.settings == settings) {
            return Ok(server);
        }
        let failed = |reason| format!("server {name}: {reason}");
        let session = open(&settings).await.map_err(failed)?;
        let listed = timeout(settings.timeout, session.list_all_tools()).await;
        let listed = listed.map_err(say).and_then(|listed| listed.map_err(say));
        let listed = listed.map_err(failed)?;
        let tools = listed.into_iter().map(|tool| {
            let description = tool.description.unwrap_or_default();
            let schema = Value::Object((*tool.input_schema).clone());
            Tool {
                server: Some(name.to_owned()),
                ..Tool::new(&tool.name, description, schema, MCP)
            }
        });
        let instructions = session
            .peer_info()
            .and_then(|info| info.instructions.clone());
        let server = Arc::new(Server {
            settings,
            session: Mutex::new(Arc::new(session)),
            tools: tools.collect(),
            instructions,
        });
        let mut servers = self.servers.lock().unwrap_or_else(PoisonError::into_inner);
        servers.insert(name.to_owned(), server.clone());
        Ok(server)
    }

    /// The call's outcome and parts.
    async fn call(&self, body: &Value) -> Result<(Outcome, Vec<Part>), String> {
        let name = body["name"].as_str().unwrap_or_default();
        let Some(server) = body["server"].as_str() else {
            return Err(format!("no server offers {name}"));
        };
        let mut params = CallToolRequestParams::new(name.to_owned());
        params.arguments = body["arguments"].as_object().cloned();
        let result = self.server(server).await?.call(params).await?;
        let outcome = match result.is_error {
            Some(true) => Outcome::Error,
            _ => Outcome::Ok,
        };
        Ok((outcome, self.parts(result).await?))
    }

    /// Text, and files put in the blobs with their types. What is neither
    /// is its JSON, as the server sent it.
    async fn parts(&self, result: CallToolResult) -> Result<Vec<Part>, String> {
        let mut parts = Vec::new();
        for block in result.content {
            parts.push(match block {
                ContentBlock::Text(text) => Part::text(text.text),
                ContentBlock::Image(ImageContent {
                    data, mime_type, ..
                })
                | ContentBlock::Audio(AudioContent {
                    data, mime_type, ..
                }) => self.blob(decode(&data)?, mime_type, None).await?,
                ContentBlock::Resource(resource) => match resource.resource {
                    ResourceContents::TextResourceContents {
                        uri,
                        mime_type,
                        text,
                        ..
                    } => {
                        let mime = mime_type.unwrap_or_else(|| "text/plain".into());
                        self.blob(text.into_bytes(), mime, file_name(&uri)).await?
                    }
                    ResourceContents::BlobResourceContents {
                        uri,
                        mime_type,
                        blob,
                        ..
                    } => {
                        let mime = mime_type.unwrap_or_else(|| "application/octet-stream".into());
                        self.blob(decode(&blob)?, mime, file_name(&uri)).await?
                    }
                    other => json_text(&other),
                },
                other => json_text(&other),
            });
        }
        Ok(parts)
    }

    async fn blob(
        &self,
        bytes: Vec<u8>,
        mime: String,
        name: Option<String>,
    ) -> Result<Part, String> {
        let blob = self.blobs.put(bytes).await.map_err(say)?;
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
        let (id, blobs) = (run.call.id, &*self.blobs);
        let close = match self.call(&run.body).await {
            Ok((outcome, parts)) => {
                close_with_parts(blobs, self.max_text_part, id, outcome, parts).await
            }
            Err(reason) => Close::failed(id, reason, None),
        };
        Command::Act(Action::Close(close))
    }
}

impl Server {
    /// Reopens the connection once if it dropped.
    async fn call(&self, params: CallToolRequestParams) -> Result<CallToolResult, String> {
        let session = self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match session.call_tool(params.clone()).await {
            Err(ServiceError::TransportClosed | ServiceError::TransportSend(_)) => {
                let session = Arc::new(open(&self.settings).await?);
                *self.session.lock().unwrap_or_else(PoisonError::into_inner) = session.clone();
                session.call_tool(params).await.map_err(say)
            }
            result => result.map_err(say),
        }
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
    let session = ClientInfo::default().serve_with_lifecycle(transport, lifecycle);
    timeout(settings.timeout, session)
        .await
        .map_err(say)?
        .map_err(say)
}

fn json_text(value: &impl Serialize) -> Part {
    let text = serde_json::to_string(value).expect("plain data");
    Part::text(text)
}

fn decode(base64: &str) -> Result<Vec<u8>, String> {
    STANDARD.decode(base64).map_err(say)
}

fn file_name(uri: &str) -> Option<String> {
    let name = uri.rsplit('/').next().filter(|name| !name.is_empty());
    name.map(str::to_owned)
}
