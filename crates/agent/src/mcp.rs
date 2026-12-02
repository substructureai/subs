use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actor_host::{Executor, Run};
use async_trait::async_trait;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::ServiceError;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientInfo, ContentBlock, ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::{Error, Tool};

const PREFERRED: ProtocolVersion = ProtocolVersion::V_2026_07_28;
const LEGACY: ProtocolVersion = ProtocolVersion::V_2025_11_25;

/// An MCP server over streamable HTTP. `headers` go with every request,
/// such as `authorization`.
#[derive(Clone, Debug)]
pub struct Connection {
    pub name: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// Runs `tool` calls on the MCP servers that offer them.
pub struct McpExecutor {
    servers: Vec<Server>,
    /// Each tool's server, by index.
    tools: HashMap<String, usize>,
}

struct Server {
    connection: Connection,
    session: Mutex<Arc<Session>>,
}

type Session = RunningService<RoleClient, ClientInfo>;

impl McpExecutor {
    /// Opens every connection and lists its tools.
    pub async fn connect(connections: Vec<Connection>) -> Result<(Self, Vec<Tool>), Error> {
        let mut executor = Self {
            servers: Vec::new(),
            tools: HashMap::new(),
        };
        let mut tools = Vec::new();
        for connection in connections {
            let failed = |reason| Error::Connection {
                connection: connection.name.clone(),
                reason,
            };
            let session = open(&connection).await.map_err(failed)?;
            let listed = session.list_all_tools().await.map_err(|e| failed(say(e)))?;
            for tool in listed {
                let name = tool.name.into_owned();
                if let Some(&first) = executor.tools.get(&name) {
                    let first = executor.servers[first].connection.name.clone();
                    return Err(Error::SameTool {
                        tool: name,
                        first,
                        second: connection.name,
                    });
                }
                executor.tools.insert(name.clone(), executor.servers.len());
                tools.push(Tool {
                    name,
                    description: tool.description.unwrap_or_default().into_owned(),
                    input_schema: Value::Object((*tool.input_schema).clone()),
                });
            }
            executor.servers.push(Server {
                connection,
                session: Mutex::new(Arc::new(session)),
            });
        }
        Ok((executor, tools))
    }

    async fn call(&self, body: &Value) -> Result<CallToolResult, String> {
        let name = body["name"].as_str().unwrap_or_default();
        let Some(&server) = self.tools.get(name) else {
            return Err(format!("no tool is named {name}"));
        };
        let mut params = CallToolRequestParams::new(name.to_owned());
        params.arguments = body["arguments"].as_object().cloned();
        self.servers[server].call(params).await
    }
}

#[async_trait]
impl Executor for McpExecutor {
    async fn run(&self, run: Run) -> Command {
        let (outcome, text) = match self.call(&run.body).await {
            Ok(result) if result.is_error == Some(true) => (Outcome::Error, text(&result)),
            Ok(result) => (Outcome::Ok, text(&result)),
            Err(reason) => (Outcome::Error, reason),
        };
        Command::Act(Action::Close(Close {
            body: Some(json!(text)),
            ..Close::new(run.call.id, outcome)
        }))
    }
}

impl Server {
    /// Reopens the connection once if it dropped.
    async fn call(&self, params: CallToolRequestParams) -> Result<CallToolResult, String> {
        let session = self.session.lock().unwrap().clone();
        match session.call_tool(params.clone()).await {
            Err(ServiceError::TransportClosed | ServiceError::TransportSend(_)) => {
                let session = Arc::new(open(&self.connection).await?);
                *self.session.lock().unwrap() = session.clone();
                session.call_tool(params).await.map_err(say)
            }
            result => result.map_err(say),
        }
    }
}

async fn open(connection: &Connection) -> Result<Session, String> {
    let mut headers = HashMap::new();
    for (name, value) in &connection.headers {
        let name = HeaderName::try_from(name);
        let value = HeaderValue::try_from(value);
        let (Ok(name), Ok(mut value)) = (name, value) else {
            return Err("its headers are not valid".into());
        };
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    let config = StreamableHttpClientTransportConfig::with_uri(connection.url.as_str())
        .custom_headers(headers);
    let transport = StreamableHttpClientTransport::from_config(config);
    let lifecycle = ClientLifecycleMode::Auto {
        preferred_versions: vec![PREFERRED, LEGACY],
        legacy_version: Some(LEGACY),
    };
    let session = ClientInfo::default().serve_with_lifecycle(transport, lifecycle);
    session.await.map_err(say)
}

/// The text in order, and a line naming anything else.
fn text(result: &CallToolResult) -> String {
    let lines = result.content.iter().map(|block| match block {
        ContentBlock::Text(text) => text.text.as_str(),
        ContentBlock::Image(_) => "[image]",
        ContentBlock::Audio(_) => "[audio]",
        _ => "[resource]",
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn say(error: impl std::fmt::Display) -> String {
    error.to_string()
}
