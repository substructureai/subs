use std::sync::Arc;

use axum::Router;
use rmcp::handler::server::router::tool::{ToolRoute, ToolRouter};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Resource, ServerCapabilities, ServerInfo, Tool};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ServerHandler, schemars, tool, tool_handler, tool_router};

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Path {
    path: String,
}

/// 200 KB of text, in 2,048 lines.
pub fn big() -> String {
    let line = |n| format!("line {n:04}{}\n", ".".repeat(90));
    (1..=2048).map(line).collect()
}

/// `ls` and `read`; reading `missing` is an error, reading `all` gives one
/// block of each kind and a resource whose URI ends in `/`, and reading
/// `big` gives `big()`.
#[derive(Clone)]
struct Files {
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Files {
    #[tool(description = "List a directory")]
    fn ls(&self, Parameters(Path { path }): Parameters<Path>) -> String {
        format!("{path}/a")
    }

    #[tool(description = "Read a file")]
    fn read(&self, Parameters(Path { path }): Parameters<Path>) -> CallToolResult {
        if path == "missing" {
            return CallToolResult::error(vec![ContentBlock::text("no such file")]);
        }
        if path == "big" {
            return CallToolResult::success(vec![ContentBlock::text(big())]);
        }
        let text = ContentBlock::text(format!("contents of {path}"));
        let png = ContentBlock::image("iVBORw0KGgo=", "image/png");
        if path != "all" {
            return CallToolResult::success(vec![text, png]);
        }
        CallToolResult::success(vec![
            text,
            png,
            ContentBlock::audio("SUQz", "audio/mpeg"),
            ContentBlock::embedded_text("file:///notes.txt", "one\ntwo\n"),
            ContentBlock::resource_link(Resource::new("file:///big.log", "big.log")),
            ContentBlock::embedded_text("file:///notes/", "three\n"),
        ])
    }
}

#[tool_handler]
impl ServerHandler for Files {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }
}

/// Tools that answer nothing, by name, of a server that may say what it
/// is for.
#[derive(Clone)]
struct Named {
    tool_router: ToolRouter<Self>,
    instructions: Option<String>,
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Named {
    fn get_info(&self) -> ServerInfo {
        let info = ServerInfo::new(ServerCapabilities::builder().enable_tools().build());
        match &self.instructions {
            Some(instructions) => info.with_instructions(instructions),
            None => info,
        }
    }
}

/// Serves `Files` on a local port, and returns its URL.
pub async fn serve() -> String {
    on_a_port(|| Files {
        tool_router: Files::tool_router(),
    })
    .await
}

/// Serves tools named `names` on a local port, and returns its URL.
pub async fn serve_tools(names: Vec<String>) -> String {
    serve_saying(names, None).await
}

/// Serves tools named `names` of a server whose instructions are
/// `instructions` on a local port, and returns its URL.
pub async fn serve_saying(names: Vec<String>, instructions: Option<&str>) -> String {
    let instructions = instructions.map(str::to_owned);
    on_a_port(move || {
        let mut tool_router = ToolRouter::new();
        for name in &names {
            let schema = serde_json::json!({"type": "object"});
            let schema = Arc::new(schema.as_object().unwrap().clone());
            let tool = Tool::new(name.clone(), format!("Does {name}."), schema);
            tool_router.add_route(ToolRoute::new(tool, String::new));
        }
        Named {
            tool_router,
            instructions: instructions.clone(),
        }
    })
    .await
}

async fn on_a_port<S: ServerHandler + Clone>(
    server: impl Fn() -> S + Send + Sync + 'static,
) -> String {
    let service: StreamableHttpService<S, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(server()),
        Default::default(),
        StreamableHttpServerConfig::default(),
    );
    let app = Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}
