use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use tokio::time::timeout;

use crate::error::say;
use crate::{Catalog, McpServer, Tool};

const PREFERRED: ProtocolVersion = ProtocolVersion::V_2026_07_28;
const LEGACY: ProtocolVersion = ProtocolVersion::V_2025_11_25;
/// The longest connecting, or listing tools, may take.
const WAIT: Duration = Duration::from_secs(10);

/// Runs `tool` calls on the MCP server each names. It connects to a server
/// when it is first used, and again when its settings in the catalog
/// change.
pub struct McpExecutor {
    catalog: Arc<dyn Catalog>,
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
    pub fn new(catalog: Arc<dyn Catalog>) -> Self {
        Self {
            catalog,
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

    async fn call(&self, body: &Value) -> Result<CallToolResult, String> {
        let name = body["name"].as_str().unwrap_or_default();
        let Some(server) = body["server"].as_str() else {
            return Err(format!("no server offers {name}"));
        };
        let mut params = CallToolRequestParams::new(name.to_owned());
        params.arguments = body["arguments"].as_object().cloned();
        self.server(server).await?.call(params).await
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
