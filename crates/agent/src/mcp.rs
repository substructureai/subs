use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::ServiceError;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientInfo, ContentBlock, ProtocolVersion,
    ResourceContents,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde::Serialize;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};
use tokio::time::timeout;

use crate::error::say;
use crate::{Catalog, McpServer, Part, Tool, close_with_parts};

/// Runs MCP tools.
pub const MCP: &str = "mcp";

const PREFERRED: ProtocolVersion = ProtocolVersion::V_2026_07_28;
const LEGACY: ProtocolVersion = ProtocolVersion::V_2025_11_25;
/// The longest connecting, or listing tools, may take.
const WAIT: Duration = Duration::from_secs(10);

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

    /// The tools of server `name`.
    pub async fn tools(&self, name: &str) -> Result<Vec<Tool>, String> {
        Ok(self.server(name).await?.tools.clone())
    }

    /// Server `name`, connected with its settings in the catalog.
    async fn server(&self, name: &str) -> Result<Arc<Server>, String> {
        let settings = self.catalog.mcp(name).await.map_err(say)?;
        let settings = settings.ok_or_else(|| format!("no mcp server is named {name}"))?;
        let kept = self.servers.lock().unwrap().get(name).cloned();
        if let Some(server) = kept.filter(|server| server.settings == settings) {
            return Ok(server);
        }
        let failed = |reason| format!("server {name}: {reason}");
        let session = open(&settings).await.map_err(failed)?;
        let listed = timeout(WAIT, session.list_all_tools()).await;
        let listed = listed.map_err(say).and_then(|listed| listed.map_err(say));
        let listed = listed.map_err(failed)?;
        let tools = listed.into_iter().map(|tool| Tool {
            name: tool.name.into_owned(),
            description: tool.description.unwrap_or_default().into_owned(),
            input_schema: Value::Object((*tool.input_schema).clone()),
            kind: MCP.into(),
            server: Some(name.to_owned()),
        });
        let server = Arc::new(Server {
            settings,
            session: Mutex::new(Arc::new(session)),
            tools: tools.collect(),
        });
        let mut servers = self.servers.lock().unwrap();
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
                ContentBlock::Text(text) => Part::Text { text: text.text },
                ContentBlock::Image(image) => {
                    let bytes = decode(&image.data)?;
                    self.blob(bytes, image.mime_type, None).await?
                }
                ContentBlock::Audio(audio) => {
                    let bytes = decode(&audio.data)?;
                    self.blob(bytes, audio.mime_type, None).await?
                }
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
            Err(reason) => Close {
                body: Some(json!(reason)),
                ..Close::new(id, Outcome::Error)
            },
        };
        Command::Act(Action::Close(close))
    }
}

impl Server {
    /// Reopens the connection once if it dropped.
    async fn call(&self, params: CallToolRequestParams) -> Result<CallToolResult, String> {
        let session = self.session.lock().unwrap().clone();
        match session.call_tool(params.clone()).await {
            Err(ServiceError::TransportClosed | ServiceError::TransportSend(_)) => {
                let session = Arc::new(open(&self.settings).await?);
                *self.session.lock().unwrap() = session.clone();
                session.call_tool(params).await.map_err(say)
            }
            result => result.map_err(say),
        }
    }
}

async fn open(settings: &McpServer) -> Result<Session, String> {
    let mut headers = HashMap::new();
    for (name, value) in &settings.headers {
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
    let transport = StreamableHttpClientTransport::from_config(config);
    let lifecycle = ClientLifecycleMode::Auto {
        preferred_versions: vec![PREFERRED, LEGACY],
        legacy_version: Some(LEGACY),
    };
    let session = ClientInfo::default().serve_with_lifecycle(transport, lifecycle);
    timeout(WAIT, session).await.map_err(say)?.map_err(say)
}

fn json_text(value: &impl Serialize) -> Part {
    let text = serde_json::to_string(value).expect("plain data");
    Part::Text { text }
}

fn decode(base64: &str) -> Result<Vec<u8>, String> {
    STANDARD.decode(base64).map_err(say)
}

fn file_name(uri: &str) -> Option<String> {
    uri.rsplit('/').next().map(str::to_owned)
}
