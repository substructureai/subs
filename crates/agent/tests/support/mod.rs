#![allow(dead_code)]

pub mod host;
pub mod mcp;
pub mod provider;
pub mod volumes;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use serde_json::{Value, json};
use substructure_agent::{
    Agent, Catalog, Config, Contents, Delta, Error, FILES, Llm, MCP, Manifest, McpServer, Message,
    ModelCall, Parser, Part, Profile, Provider, RemoteExecutor, RemoteWorker, Reply, Role, Secret,
    Target, Tool, Toolset, Volume, render,
};
use substructure_host::Blob;
use tokio::net::TcpListener;
use tokio::sync::Notify;

/// A config node's patch names every field a config has: it is a whole
/// config.
pub fn whole(node: &Value) -> bool {
    let fields = |config: &Value| {
        let fields = config.as_object().map(|config| config.keys().cloned());
        fields.map(|fields| fields.collect::<std::collections::BTreeSet<_>>())
    };
    fields(&node["config"]) == fields(&json!(config(Provider::Anthropic)))
}

pub const PROVIDERS: [Provider; 2] = [Provider::Anthropic, Provider::Openai];

pub const LEAD: &str = "claude-opus-5-5";
pub const RESEARCHER: &str = "claude-sonnet-5-5";

/// Anthropic's answer to a request over the model's context.
pub const TOO_LONG: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 208310 tokens > 200000 maximum"}}"#;

/// A catalog whose manifest may change while it is used. Its next worker
/// lookup can be held, and its executors can be down.
#[derive(Default)]
pub struct Changing {
    pub manifest: Mutex<Manifest>,
    pub hold: Hold,
    pub executors_down: bool,
}

impl Changing {
    pub fn new(manifest: Manifest) -> Arc<Self> {
        Arc::new(Self {
            manifest: Mutex::new(manifest),
            ..Self::default()
        })
    }

    fn now(&self) -> Manifest {
        self.manifest.lock().unwrap().clone()
    }
}

#[async_trait]
impl Catalog for Changing {
    async fn agent(&self, tenant: &str, name: &str) -> Result<Option<Agent>, String> {
        self.now().agent(tenant, name).await
    }

    async fn llm(&self, tenant: &str, name: &str) -> Result<Option<Llm>, String> {
        self.now().llm(tenant, name).await
    }

    async fn mcp(&self, tenant: &str, name: &str) -> Result<Option<McpServer>, String> {
        self.now().mcp(tenant, name).await
    }

    async fn servers(&self, tenant: &str) -> Result<Vec<String>, String> {
        self.now().servers(tenant).await
    }

    async fn model(&self, tenant: &str, llm: &str, model: &str) -> Result<Profile, String> {
        self.now().model(tenant, llm, model).await
    }

    async fn worker(&self, tenant: &str, name: &str) -> Result<Option<RemoteWorker>, String> {
        if self.hold.armed.swap(false, Ordering::SeqCst) {
            self.hold.held.notify_one();
            self.hold.go.notified().await;
        }
        self.now().worker(tenant, name).await
    }

    async fn volume(&self, tenant: &str, name: &str) -> Result<Option<Volume>, String> {
        self.now().volume(tenant, name).await
    }

    async fn toolset(&self, tenant: &str, name: &str) -> Result<Option<Toolset>, String> {
        self.now().toolset(tenant, name).await
    }

    async fn executor(&self, tenant: &str, kind: &str) -> Result<Option<RemoteExecutor>, String> {
        if self.executors_down {
            return Err("the catalog is down".into());
        }
        self.now().executor(tenant, kind).await
    }
}

/// Holds the next worker lookup once armed, until let go.
#[derive(Clone, Default)]
pub struct Hold {
    armed: Arc<AtomicBool>,
    held: Arc<Notify>,
    go: Arc<Notify>,
}

impl Hold {
    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    pub async fn held(&self) {
        let held = tokio::time::timeout(Duration::from_secs(10), self.held.notified());
        held.await.expect("a held lookup");
    }

    pub fn release(&self) {
        self.go.notify_one();
    }
}

/// `agents` on Anthropic block `claude` at `url`, with MCP servers `mcp`.
pub fn manifest(url: &str, agents: Vec<(&str, Agent)>, mcp: Vec<(&str, McpServer)>) -> Manifest {
    let agents = agents.into_iter().map(|(name, agent)| (name.into(), agent));
    let mcp = mcp.into_iter().map(|(name, server)| (name.into(), server));
    Manifest {
        agents: agents.collect(),
        llms: HashMap::from([("claude".into(), llm(Provider::Anthropic, url))]),
        mcp: mcp.collect(),
        ..Manifest::default()
    }
}

/// An agent on block `claude`.
pub fn agent(model: &str) -> Agent {
    Agent {
        max_tokens: Some(64_000),
        ..Agent::new("claude", model)
    }
}

/// Serves `app` on a local port, and returns its URL.
pub async fn listen(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// The text of the last block of `request`, or of the tool result it is.
pub fn last_said(request: &Value) -> &str {
    let messages = request["messages"].as_array().unwrap();
    let content = messages.last().unwrap()["content"].as_array().unwrap();
    let last = content.last().unwrap();
    last["text"]
        .as_str()
        .or(last["content"][0]["text"].as_str())
        .unwrap()
}

/// The system text a request to Anthropic has.
pub fn system_of(request: &Value) -> String {
    request["system"][0]["text"].as_str().unwrap().to_owned()
}

/// `text` with each snapshot's id as `REF`.
pub fn masked(text: &str) -> String {
    let refs = provider::refs(text).into_iter();
    refs.fold(text.to_owned(), |text, id| text.replace(&id, "REF"))
}

/// A model block at `url`, with a key.
pub fn llm(provider: Provider, url: &str) -> Llm {
    Llm {
        base_url: Some(url.into()),
        key: Some(Secret("key".into())),
        ..Llm::new(provider)
    }
}

/// A current model.
pub fn model(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "claude-opus-5-5",
        Provider::Openai => "gpt-5.1",
    }
}

/// A call on `provider`'s own API with `config`.
pub fn target(provider: Provider, config: &Config) -> Target {
    Target::new(&Llm::new(provider), config).unwrap()
}

/// A config of model block `llm` on a model nothing is known of, with an
/// effort, so thinking settings are in the bytes, and the `max_tokens`
/// Anthropic needs.
pub fn config(provider: Provider) -> Config {
    let effort = match provider {
        Provider::Anthropic => "high",
        Provider::Openai => "medium",
    };
    Config {
        llm: "llm".into(),
        model: model(provider).into(),
        system: "You are a careful engineer.".into(),
        servers: String::new(),
        tools: vec![tool("ls"), tool("read")],
        deferred: Vec::new(),
        effort: Some(effort.into()),
        max_tokens: (provider == Provider::Anthropic).then_some(64_000),
        cache_ttl: None,
        limits: Profile::default(),
        attachments_dir: "attachments".into(),
        results_dir: "results".into(),
        volumes: Vec::new(),
        send_files: false,
        max_attachment_in_context: None,
        max_result_in_context: None,
        depth: 0,
        max_depth: 2,
        max_model_calls: None,
        compact_at: 0.8,
        compaction: Default::default(),
        subagents: Vec::new(),
        mcp: Vec::new(),
        toolsets: Vec::new(),
        defer: false,
        worker: None,
        codemode: None,
    }
}

fn tool(name: &str) -> Tool {
    let schema = json!({"type": "object", "properties": {"path": {"type": "string"}}});
    Tool {
        server: Some("disk".into()),
        ..Tool::new(name, format!("{name} a path"), schema, MCP)
    }
}

pub fn call(id: &str, path: &str) -> Part {
    Part::ToolCall {
        id: id.into(),
        name: "read".into(),
        arguments: json!({ "path": path }).to_string(),
    }
}

pub fn thought(provider: Provider, text: &str) -> Part {
    Part::Reasoning {
        provider,
        block: json!({"type": "thinking", "thinking": text, "signature": "c2ln"}),
        binding: None,
    }
}

pub fn assistant(content: Vec<Part>) -> Message {
    Message {
        content,
        ..Message::assistant("")
    }
}

/// Parallel tool calls with thinking between them and one failing, then a
/// turn with one call.
pub fn conversation(provider: Provider) -> Vec<Message> {
    vec![
        Message::user("What's in src?"),
        assistant(vec![
            thought(provider, "Look first."),
            Part::text("Let me look."),
            call("c1", "src"),
            thought(provider, "And the readme."),
            call("c2", "README"),
        ]),
        Message::tool("c1", "lib.rs main.rs"),
        Message {
            error: true,
            ..Message::tool("c2", "no such file")
        },
        Message {
            tokens: Some(1200),
            ..Message::assistant("One file.")
        },
        Message::user("Open lib.rs"),
        assistant(vec![call("c3", "src/lib.rs")]),
        Message::tool("c3", "mod a;"),
        Message::assistant("It declares one module."),
        Message::user("Thanks"),
    ]
}

/// A blob part of `bytes`, and its bytes by hash.
pub fn blob(bytes: &[u8], mime: &str, name: &str) -> (Part, (String, Vec<u8>)) {
    let Blob { hash, size } = Blob::new(bytes);
    let contents = (hash.clone(), bytes.to_vec());
    let part = Part::Blob {
        hash,
        size,
        mime: mime.into(),
        name: Some(name.into()),
        shown: true,
    };
    (part, contents)
}

/// The conversation with an image, a text file, a PDF and a file not shown
/// attached to its first message, and an image and the text file in its
/// first tool result.
pub fn attached(provider: Provider) -> (Vec<Message>, Contents) {
    let (image, png) = blob(b"\x89PNG", "image/png", "shot.png");
    let (notes, md) = blob(b"# Notes\nRead src first.\n", "text/markdown", "notes.md");
    let (spec, pdf) = blob(b"%PDF-1.7", "application/pdf", "spec.pdf");
    let (mut log, _) = blob(b"a long log", "text/plain", "log.txt");
    if let Part::Blob { shown, .. } = &mut log {
        *shown = false;
    }
    let named = Part::text("File log.txt is not shown.");
    let mut path = conversation(provider);
    path[0]
        .content
        .extend([image.clone(), notes.clone(), spec, log, named]);
    path[2].content.extend([image, notes]);
    (path, HashMap::from([png, md, pdf]))
}

/// The conversation, and the conversation with attachments.
pub fn cases(provider: Provider) -> [(Vec<Message>, Contents); 2] {
    [(conversation(provider), HashMap::new()), attached(provider)]
}

/// Each request the path makes: every prefix that ends on a user message or
/// the last of a run of tool results.
pub fn requests(
    path: &[Message],
    config: &Config,
    provider: Provider,
    contents: &Contents,
) -> Vec<Vec<u8>> {
    let last_of_run = |end: usize| path.get(end).is_none_or(|next| next.role != Role::Tool);
    (1..=path.len())
        .filter(|&end| path[end - 1].role != Role::Assistant && last_of_run(end))
        .map(|end| rendered(provider, &path[..end], config, contents).unwrap())
        .collect()
}

/// The request `path` makes on `provider` with `config`.
pub fn rendered(
    provider: Provider,
    path: &[Message],
    config: &Config,
    contents: &Contents,
) -> Result<Vec<u8>, Error> {
    let target = target(provider, config);
    render(path, &ModelCall::default(), config, &target, contents)
}

/// The names of the tools a request offers, on either provider, but the
/// file tools, which every agent has.
pub fn tools(request: &Value) -> Vec<&str> {
    let names = all_tools(request).into_iter();
    names.filter(|name| !FILE_TOOLS.contains(name)).collect()
}

/// The names of the tools a request offers, on either provider.
pub fn all_tools(request: &Value) -> Vec<&str> {
    let tools = request["tools"].as_array().map(Vec::as_slice);
    let tools = tools.unwrap_or_default().iter();
    let tools = tools.map(|tool| tool.get("function").unwrap_or(tool));
    tools.map(|tool| tool["name"].as_str().unwrap()).collect()
}

/// The names of `tools`, but the file tools.
pub fn named(tools: &[Tool]) -> Vec<&str> {
    let tools = tools
        .iter()
        .filter(|tool| tool.server.as_deref() != Some(FILES));
    tools.map(|tool| tool.name.as_str()).collect()
}

pub const FILE_TOOLS: [&str; 10] = [
    "Grep",
    "file_copy",
    "file_delete",
    "file_diff",
    "file_edit",
    "file_history",
    "file_list",
    "file_merge",
    "file_read",
    "file_write",
];

/// A stream of SSE data lines.
pub fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n")).collect()
}

/// Reads a whole stream, as the executor will line by line.
pub fn parse(provider: Provider, stream: &str) -> Result<(Vec<Delta>, Reply), Error> {
    let mut parser = Parser::new(provider);
    let mut deltas = Vec::new();
    for line in stream.lines() {
        deltas.extend(parser.line(line)?);
    }
    Ok((deltas, parser.finish()?))
}

/// `later` holds everything `earlier` did, unchanged and in order, once
/// cache breakpoints are taken out: as JSON, and as bytes.
pub fn assert_extends(later: &[u8], earlier: &[u8]) {
    let parse = |bytes: &[u8]| {
        let mut value = serde_json::from_slice(bytes).unwrap();
        strip(&mut value);
        value
    };
    assert!(
        extends(&parse(later), &parse(earlier)),
        "{}\ndoes not extend\n{}",
        text(later),
        text(earlier)
    );
    let later = text(later).replace(BREAKPOINT, "");
    let earlier = text(earlier).replace(BREAKPOINT, "");
    assert!(later.starts_with(earlier.trim_end_matches([']', '}'])));
}

const BREAKPOINT: &str = r#""cache_control":{"type":"ephemeral"},"#;

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn strip(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            map.values_mut().for_each(strip);
        }
        Value::Array(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}

/// Equal, except that an array may run on past its end and its last item
/// may itself run on.
fn extends(later: &Value, earlier: &Value) -> bool {
    match (later, earlier) {
        (Value::Array(later), Value::Array(earlier)) => match earlier.split_last() {
            None => true,
            Some((last, rest)) => {
                later.len() >= earlier.len()
                    && later[..rest.len()] == *rest
                    && extends(&later[rest.len()], last)
            }
        },
        (Value::Object(later), Value::Object(earlier)) => {
            later.len() == earlier.len()
                && earlier
                    .iter()
                    .all(|(key, value)| later.get(key).is_some_and(|l| extends(l, value)))
        }
        _ => later == earlier,
    }
}

/// The text of each tool result of `message`, in order.
pub fn results(message: &Value) -> Vec<String> {
    let results = message["content"].as_array().unwrap().iter();
    let text = |result: &Value| result["content"][0]["text"].as_str().unwrap().to_owned();
    results.map(text).collect()
}
