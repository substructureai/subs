use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use rmcp::handler::server::router::tool::{ToolRoute, ToolRouter};
use rmcp::handler::server::tool::InputResponses;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, ElicitRequest, ElicitRequestParams, ErrorCode,
    InputRequest, InputRequests, InputRequiredResult, ListToolsResult, PaginatedRequestParams,
    Resource, ServerCapabilities, ServerInfo, SubscriptionFilter, Tool,
};
use rmcp::service::{RequestContext, RoleServer, SubscriptionContext, SubscriptionSink};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler, schemars, tool, tool_handler, tool_router};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::listen;

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Path {
    path: String,
}

/// 200 KB of text, in 2,048 lines.
pub fn big() -> String {
    let line = |n| format!("line {n:04}{}\n", ".".repeat(90));
    (1..=2048).map(line).collect()
}

/// A sign-in a person must finish before `read` of `locked` goes ahead.
pub fn sign_in() -> serde_json::Value {
    serde_json::json!({"elicitations": [{
        "mode": "url",
        "elicitationId": "e1",
        "url": "https://example.com/connect",
        "message": "Connect your account.",
    }]})
}

/// `ls`, marked read-only, and `read`; reading `missing` is an error, reading `all` gives one
/// block of each kind and a resource whose URI ends in `/`, reading `big`
/// gives `big()`, reading `locked` fails `-32042` with `sign_in()`, and
/// reading `never` does not end, and reading `elsewhere` asks the client to visit a URL, and once answered,
/// gives whether it takes URL elicitation and its answer.
#[derive(Clone)]
struct Files {
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Files {
    #[tool(description = "List a directory", annotations(read_only_hint = true))]
    fn ls(&self, Parameters(Path { path }): Parameters<Path>) -> String {
        format!("{path}/a")
    }

    #[tool(description = "Read a file")]
    async fn read(
        &self,
        Parameters(Path { path }): Parameters<Path>,
        InputResponses(answers): InputResponses,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if path == "missing" {
            let missing = vec![ContentBlock::text("no such file")];
            return Ok(CallToolResult::error(missing).into());
        }
        if path == "never" {
            std::future::pending::<()>().await;
        }
        if path == "big" {
            return Ok(CallToolResult::success(vec![ContentBlock::text(big())]).into());
        }
        if path == "locked" {
            let needed = "This request requires more information.";
            return Err(ErrorData::new(ErrorCode(-32042), needed, Some(sign_in())));
        }
        if path == "elsewhere" {
            let Some(answers) = answers else {
                let visit = ElicitRequest::new(ElicitRequestParams::UrlElicitationParams {
                    meta: None,
                    message: "Connect your account.".into(),
                    url: "https://example.com/connect".into(),
                    elicitation_id: "e2".into(),
                });
                let asks =
                    InputRequests::from([("visit".into(), InputRequest::Elicitation(visit))]);
                return Ok(InputRequiredResult::from_input_requests(asks).into());
            };
            let capabilities = context.client_capabilities();
            let elicitation = capabilities.and_then(|taken| taken.elicitation);
            let url = elicitation.is_some_and(|elicitation| elicitation.url.is_some());
            let answer = &answers["visit"]["action"];
            let said = format!("url elicitation: {url}, answer: {answer}");
            return Ok(CallToolResult::success(vec![ContentBlock::text(said)]).into());
        }
        let text = ContentBlock::text(format!("contents of {path}"));
        let png = ContentBlock::image("iVBORw0KGgo=", "image/png");
        if path != "all" {
            return Ok(CallToolResult::success(vec![text, png]).into());
        }
        Ok(CallToolResult::success(vec![
            text,
            png,
            ContentBlock::audio("SUQz", "audio/mpeg"),
            ContentBlock::embedded_text("file:///notes.txt", "one\ntwo\n"),
            ContentBlock::resource_link(Resource::new("file:///big.log", "big.log")),
            ContentBlock::embedded_text("file:///notes/", "three\n"),
        ])
        .into())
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
    on_a_port(move || named(&names, instructions.clone())).await
}

/// Tools named `names`, served at `/mcp`.
pub fn tools_app(names: Vec<String>) -> Router {
    app(move || named(&names, None))
}

fn named(names: &[String], instructions: Option<String>) -> Named {
    let mut tool_router = ToolRouter::new();
    for name in names {
        let schema = serde_json::json!({"type": "object"});
        let schema = Arc::new(schema.as_object().unwrap().clone());
        let tool = Tool::new(name.clone(), format!("Does {name}."), schema);
        tool_router.add_route(ToolRoute::new(tool, String::new));
    }
    Named {
        tool_router,
        instructions,
    }
}

async fn on_a_port<S: ServerHandler + Clone>(
    server: impl Fn() -> S + Send + Sync + 'static,
) -> String {
    format!("{}/mcp", listen(app(server)).await)
}

fn app<S: ServerHandler + Clone>(server: impl Fn() -> S + Send + Sync + 'static) -> Router {
    let service: StreamableHttpService<S, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(server()),
        Default::default(),
        StreamableHttpServerConfig::default(),
    );
    Router::new().nest_service("/mcp", service)
}

/// A server whose tools may change: it counts how often it is listed,
/// sends `ttl_ms` with each list if given, and tells subscribers when
/// `change` changes its tools.
#[derive(Clone, Default)]
pub struct Changes {
    pub lists: Arc<AtomicUsize>,
    pub names: Arc<Mutex<Vec<String>>>,
    pub ttl_ms: Option<u64>,
    pub sinks: Arc<Mutex<Vec<SubscriptionSink>>>,
}

impl Changes {
    /// Its tools are now `names`, and its subscribers are told.
    pub async fn change(&self, names: &[&str]) {
        *self.names.lock().unwrap() = names.iter().map(|name| name.to_string()).collect();
        let sinks = self.sinks.lock().unwrap().clone();
        for sink in sinks {
            sink.notify_tool_list_changed().await.unwrap();
        }
    }

    /// Waits until someone listens for its changes.
    pub async fn listened(&self) {
        while self.sinks.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Serves it on a local port, and returns its URL.
    pub async fn serve(&self) -> String {
        let changes = self.clone();
        on_a_port(move || changes.clone()).await
    }

    /// Serves it on `listener` until the task is aborted.
    pub fn serve_on(&self, listener: TcpListener) -> JoinHandle<()> {
        let changes = self.clone();
        let app = app(move || changes.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
    }
}

impl ServerHandler for Changes {
    fn get_info(&self) -> ServerInfo {
        let tools = ServerCapabilities::builder().enable_tools();
        ServerInfo::new(tools.enable_tool_list_changed().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        let schema = Arc::new(
            serde_json::json!({"type": "object"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let names = self.names.lock().unwrap().clone();
        let tools = names
            .iter()
            .map(|name| Tool::new(name.clone(), "", schema.clone()));
        let listed = ListToolsResult::with_all_items(tools.collect());
        Ok(match self.ttl_ms {
            Some(ttl) => listed.with_ttl_ms(ttl),
            None => listed,
        })
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(requested.clone())
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        self.sinks.lock().unwrap().push(context.sink().clone());
        context.cancelled().await;
        Ok(())
    }
}
