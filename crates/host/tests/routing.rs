use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use substructure_host::event_store::Seq;
use substructure_host::llm::{
    CallContext, InMemoryTokenDeltaTransport, LlmBlock, LlmBlocks, LlmCallError, LlmCallable,
    LlmProviderRegistry, LlmProviderTrait, LlmTask,
};
use substructure_host::protocol::{
    AgentConfig, AgentConfigPatch, AgentTool, ClientInput, Content, DraftMessage, ErrorCode,
    Handler, LlmResponse, PromptContent, PromptRequest, QueueMode, Role, SessionOwner, Subagent,
    SubagentTools, ToolCall, ToolCallFunction, WorkerRef,
};
use substructure_host::protocol::{Issuer, Requester, Subject};
use substructure_host::providers::sqlite::{
    SqliteAlarms, SqliteDb, SqliteQueue, SqliteSecretStore, SqliteSessionIndexStore,
};
use substructure_host::runtime::connector::ConnectorTask;
use substructure_host::session::events::{DecisionErrored, EventPayload};
use substructure_host::session::subscriptions::{SessionSubscriptionSpec, SubscriptionScope};
use substructure_host::span::SpanContext;
use substructure_host::subagent::SubagentTask;
use substructure_host::transport::ag_ui::events::AgUiEvent;
use substructure_host::transport::ag_ui::run as ag_ui_run;
use substructure_host::transport::ag_ui::translator::run_ag_ui_translation;
use substructure_host::transport::channel::ChannelContext;
use substructure_host::transport::push::PushAdapter;
use substructure_host::worker::{
    AgentEntry, Hosting, SessionSeed, StaticAgentDirectory, WorkerBlock,
};
use substructure_host::{Caller, HandleClientInput, Runtime, RuntimeConfig, RuntimeDeps};
use tokio_util::sync::CancellationToken;

const TENANT: &str = "default";

#[derive(Default)]
struct StubModel {
    reply: String,
    seen: Mutex<Vec<PromptRequest>>,
    script: Mutex<Vec<ToolCall>>,
    follow_up: Mutex<Option<String>>,
    stall: Mutex<Option<String>>,
}

fn answered_session(request: &PromptRequest) -> Option<String> {
    let answer = request.messages.iter().rfind(|m| m.role == Role::Tool)?;
    let text = answer.content.as_ref().map(PromptContent::text_owned)?;
    let answer: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(answer.get("session")?.as_str()?.to_string())
}

#[async_trait]
impl LlmCallable for StubModel {
    async fn call(
        &self,
        request: &PromptRequest,
        _ctx: &CallContext<'_>,
    ) -> Result<LlmResponse, LlmCallError> {
        self.seen.lock().unwrap().push(request.clone());
        let stall = self.stall.lock().unwrap().clone();
        if stall.is_some_and(|text| {
            request.messages.iter().any(|m| {
                m.role == Role::User
                    && m.content.as_ref().map(PromptContent::text_owned).as_deref() == Some(&text)
            })
        }) {
            return std::future::pending().await;
        }
        if let Some(scripted) = self.script.lock().unwrap().pop() {
            return Ok(LlmResponse {
                model: request.model.clone(),
                content: None,
                tool_calls: vec![scripted],
                finish_reason: Some("tool_calls".to_string()),
                usage: None,
                cost: None,
                images: vec![],
                reasoning: None,
            });
        }
        let answers = request
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .count();
        let follow_up = self.follow_up.lock().unwrap().clone();
        if let (Some(name), 1, Some(session)) = (follow_up, answers, answered_session(request)) {
            let arguments = match name.as_str() {
                "subagent" => {
                    format!(r#"{{"agent":"helper","message":"again","session":"{session}"}}"#)
                }
                _ => format!(r#"{{"message":"again","session":"{session}"}}"#),
            };
            return Ok(LlmResponse {
                model: request.model.clone(),
                content: None,
                tool_calls: vec![ToolCall {
                    id: "tc-2".to_string(),
                    call_type: "function".to_string(),
                    function: ToolCallFunction { name, arguments },
                }],
                finish_reason: Some("tool_calls".to_string()),
                usage: None,
                cost: None,
                images: vec![],
                reasoning: None,
            });
        }
        let answered = answers > 0;
        if let (false, Some(tool)) = (answered, request.tools.as_ref().and_then(|t| t.first())) {
            return Ok(LlmResponse {
                model: request.model.clone(),
                content: None,
                tool_calls: vec![ToolCall {
                    id: "tc-1".to_string(),
                    call_type: "function".to_string(),
                    function: ToolCallFunction {
                        name: tool.name.clone(),
                        arguments: r#"{"message":"do it"}"#.to_string(),
                    },
                }],
                finish_reason: Some("tool_calls".to_string()),
                usage: None,
                cost: None,
                images: vec![],
                reasoning: None,
            });
        }
        Ok(LlmResponse {
            model: request.model.clone(),
            content: Some(self.reply.clone()),
            tool_calls: vec![],
            finish_reason: Some("stop".to_string()),
            usage: None,
            cost: None,
            images: vec![],
            reasoning: None,
        })
    }
}

struct StubProvider(Arc<StubModel>);

#[async_trait]
impl LlmProviderTrait for StubProvider {
    async fn resolve(&self, _owner: &SessionOwner) -> Result<Arc<dyn LlmCallable>, String> {
        Ok(self.0.clone())
    }
}

fn tmpdir() -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("subs-routing-test-{nanos}-{seq}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(llm: &str) -> AgentConfig {
    AgentConfig {
        llm: Some(llm.to_string()),
        model: "stub-model".to_string(),
        system: Some("Be brief.".to_string()),
        ..Default::default()
    }
}

fn engine_hosted(llm: &str) -> AgentEntry {
    AgentEntry {
        config: Some(config(llm)),
        hosting: Hosting::Engine,
        events: None,
    }
}

fn worker_hosted(llm: &str) -> AgentEntry {
    AgentEntry {
        config: Some(config(llm)),
        hosting: Hosting::Worker("w".to_string()),
        events: None,
    }
}

fn unconfigured_worker() -> AgentEntry {
    AgentEntry {
        config: None,
        hosting: Hosting::Worker("w".to_string()),
        events: None,
    }
}

fn workers(url: &str) -> BTreeMap<String, WorkerBlock> {
    BTreeMap::from([("w".to_string(), block(url))])
}

fn team(boss: AgentConfig) -> BTreeMap<String, AgentEntry> {
    BTreeMap::from([
        (
            "boss".to_string(),
            AgentEntry {
                config: Some(boss),
                hosting: Hosting::Engine,
                events: None,
            },
        ),
        ("helper".to_string(), engine_hosted("claude")),
    ])
}

fn helper(defer: Option<bool>) -> Subagent {
    Subagent {
        id: "helper".to_string(),
        description: "Does the work.".to_string(),
        defer,
        prefix: None,
        mode: None,
        branch: None,
    }
}

fn delegating(subagent_tools: Option<SubagentTools>) -> AgentConfig {
    AgentConfig {
        subagents: vec![helper(None)],
        subagent_tools,
        ..config("claude")
    }
}

fn block(url: &str) -> WorkerBlock {
    WorkerBlock {
        url: Some(url.to_string()),
        compress: None,
    }
}

struct Harness {
    runtime: Arc<Runtime>,
    model: Arc<StubModel>,
    issuer: Issuer,
    _adapter: Arc<PushAdapter>,
}

async fn start(agents: BTreeMap<String, AgentEntry>) -> Harness {
    start_with(agents, Issuer::app(), BTreeMap::new(), None).await
}

async fn start_workers(
    agents: BTreeMap<String, AgentEntry>,
    workers: BTreeMap<String, WorkerBlock>,
    default_worker: Option<&str>,
) -> Harness {
    start_with(
        agents,
        Issuer::app(),
        workers,
        default_worker.map(str::to_string),
    )
    .await
}

async fn start_with(
    agents: BTreeMap<String, AgentEntry>,
    issuer: Issuer,
    workers: BTreeMap<String, WorkerBlock>,
    default_worker: Option<String>,
) -> Harness {
    let db = SqliteDb::open(
        tmpdir().join("subs.db").to_str().unwrap(),
        std::time::Duration::from_secs(5),
    )
    .unwrap();

    let model = Arc::new(StubModel {
        reply: "hello from the engine".to_string(),
        seen: Mutex::new(Vec::new()),
        script: Mutex::new(Vec::new()),
        follow_up: Mutex::new(None),
        stall: Mutex::new(None),
    });
    let providers = LlmProviderRegistry::new(BTreeMap::from([(
        "claude".to_string(),
        Arc::new(StubProvider(model.clone())) as Arc<dyn LlmProviderTrait>,
    )]));

    let directory = Arc::new(
        StaticAgentDirectory::new(
            TENANT.to_string(),
            agents,
            LlmBlocks::from_iter([
                ("claude".to_string(), LlmBlock::engine()),
                ("byo".to_string(), LlmBlock::worker(None)),
            ]),
        )
        .with_workers(workers, default_worker),
    );

    let config = RuntimeConfig::default();
    let runtime = substructure_host::start(
        RuntimeDeps {
            blobs: std::sync::Arc::new(substructure_host::runtime::blob::Nowhere),
            outbound: None,
            sessions: Arc::new(
                substructure_host::providers::sqlite::SqliteSessionStores::new(db.clone()),
            ),
            readers: Vec::new(),
            secrets: Arc::new(SqliteSecretStore::new(db.clone(), None)),
            agents: directory.clone(),
            llm: Arc::new(providers),
            llm_task_queue: Arc::new(SqliteQueue::<LlmTask>::new(
                db.clone(),
                std::time::Duration::from_secs(60),
            )),
            system1: Arc::new(substructure_host::runtime::system1::System1Registry::default()),
            system1_task_queue: Arc::new(SqliteQueue::<
                substructure_host::runtime::system1::System1Task,
            >::new(
                db.clone(), std::time::Duration::from_secs(60)
            )),
            subagent_task_queue: Arc::new(SqliteQueue::<SubagentTask>::new(
                db.clone(),
                std::time::Duration::from_secs(60),
            )),
            connections: None,
            plugins: std::sync::Arc::new(substructure_host::plugins::StaticPlugins::default()),
            connector_task_queue: Arc::new(SqliteQueue::<ConnectorTask>::new(
                db.clone(),
                std::time::Duration::from_secs(60),
            )),
            script_task_queue: Arc::new(SqliteQueue::<
                substructure_host::runtime::script::ScriptTask,
            >::new(
                db.clone(), std::time::Duration::from_secs(60)
            )),
            worker_queue: Arc::new(SqliteQueue::new(
                db.clone(),
                std::time::Duration::from_secs(300),
            )),
            session_index_store: Arc::new(SqliteSessionIndexStore::new(db.clone()).unwrap()),
            alarms: Arc::new(SqliteAlarms::new(db.clone())),
            token_delta_transport: Arc::new(InMemoryTokenDeltaTransport::new()),
        },
        config,
    )
    .await;

    let adapter = Arc::new(PushAdapter::new(
        runtime.clone(),
        directory,
        Arc::new(SqliteSecretStore::new(db, None)),
        8,
    ));
    adapter.start().await;

    Harness {
        runtime,
        model,
        issuer,
        _adapter: adapter,
    }
}

async fn turn(h: &Harness, agent_id: &str, text: &str) -> Vec<EventPayload> {
    let session_id = uuid::Uuid::now_v7().to_string();
    drain(h, &session_id, agent_id, text, |e| {
        matches!(
            e,
            EventPayload::TurnCompleted(_)
                | EventPayload::DecisionErrored(DecisionErrored {
                    retryable: false,
                    ..
                })
        )
    })
    .await
}

async fn turn_completed(h: &Harness, agent_id: &str, text: &str) -> Vec<EventPayload> {
    let session_id = uuid::Uuid::now_v7().to_string();
    drain(h, &session_id, agent_id, text, |e| {
        matches!(e, EventPayload::TurnCompleted(_))
    })
    .await
}

async fn drain(
    h: &Harness,
    session_id: &str,
    agent_id: &str,
    text: &str,
    stop: impl Fn(&EventPayload) -> bool,
) -> Vec<EventPayload> {
    let session_id = session_id.to_string();
    let caller = Caller::System {
        tenant_id: TENANT.to_string(),
    };
    let turn_id = h
        .runtime
        .handle_client_input(HandleClientInput {
            session_id: session_id.clone(),
            caller: caller.clone(),
            agent: None,
            worker: None,
            owner: SessionOwner {
                tenant_id: TENANT.to_string(),
                requester: Requester::new(
                    Subject::new(h.issuer.clone(), "user-1".to_string()),
                    Default::default(),
                ),
                metadata: Default::default(),
            },
            input: ClientInput::Message {
                agent_id: agent_id.to_string(),
                turn_id: None,
                message: DraftMessage {
                    id: None,
                    role: Role::User,
                    content: Some(Content::Text(text.to_string())),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning: None,
                },
                stream: false,
                queue: Default::default(),
            },
            span: SpanContext::root(),
        })
        .await
        .expect("the input is accepted")
        .turn_id;

    let mut events = h
        .runtime
        .stream(
            SessionSubscriptionSpec {
                session_id,
                caller,
                scope: SubscriptionScope::Turn { turn_id },
            },
            Some(Seq(0)),
        )
        .await
        .expect("streams");

    let mut seen = Vec::new();
    let drained = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            let terminal = stop(&event.payload);
            seen.push(event.payload);
            if terminal {
                return;
            }
        }
    })
    .await;
    assert!(drained.is_ok(), "the turn did not settle: {seen:#?}");
    seen
}

#[tokio::test]
async fn a_declared_agent_runs_a_turn_in_engine() {
    let h = start(BTreeMap::from([(
        "assistant".to_string(),
        engine_hosted("claude"),
    )]))
    .await;

    let events = turn(&h, "assistant", "hi").await;
    let completed = events
        .iter()
        .find_map(|e| match e {
            EventPayload::TurnCompleted(t) => Some(t),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the turn completes: {events:#?}"));
    assert_eq!(
        completed.turn_calls.llm.count, 1,
        "the turn counts its model call"
    );
    assert!(completed.turn_started_at.is_some());

    let seen = h.model.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "one model call");
    let roles: Vec<_> = seen[0].messages.iter().map(|m| &m.role).collect();
    assert!(
        matches!(roles[..], [Role::System, Role::User]),
        "the declared `system` is the prompt's first message; got {roles:?}"
    );
    assert_eq!(seen[0].model, "stub-model", "the declared model is used");
}

#[tokio::test]
async fn an_undeclared_agent_fails_fast() {
    let h = start(BTreeMap::from([(
        "assistant".to_string(),
        engine_hosted("claude"),
    )]))
    .await;

    let events = turn(&h, "assistnat", "hi").await;
    let failed = events.iter().find_map(|e| match e {
        EventPayload::DecisionErrored(f) => Some(f),
        _ => None,
    });
    let failed = failed.expect("the decision fails: {events:#?}");
    assert!(
        failed.error.message.contains("no [agent.assistnat]"),
        "the error names the file and the agent; got {}",
        failed.error.message
    );
    assert!(
        failed.error.message.contains("assistant"),
        "and says what was declared; got {}",
        failed.error.message
    );
    assert!(h.model.seen.lock().unwrap().is_empty(), "no model call");
}

#[tokio::test]
async fn an_undeclared_agent_routes_to_the_project_worker() {
    let worker = configuring_worker(config("claude")).await;
    let h = start_workers(
        BTreeMap::new(),
        BTreeMap::from([("w".to_string(), block(&worker.url()))]),
        Some("w"),
    )
    .await;

    let events = turn_completed(&h, "invented-on-the-spot", "hi").await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the worker's config runs the turn: {events:#?}"
    );
    assert!(worker.calls() > 0, "the project worker decides");
    assert!(
        worker.request("session.start").is_some(),
        "the invented agent's start reaches the project worker"
    );
    assert_eq!(h.model.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_session_brings_its_own_address_to_a_declared_worker() {
    let worker = configuring_worker(config("claude")).await;
    let h = start_workers(
        BTreeMap::new(),
        BTreeMap::from([("w".to_string(), WorkerBlock::default())]),
        None,
    )
    .await;
    let session_id = uuid::Uuid::now_v7().to_string();
    let caller = Caller::System {
        tenant_id: TENANT.to_string(),
    };
    let owner = SessionOwner {
        tenant_id: TENANT.to_string(),
        requester: Requester::new(
            Subject::new(h.issuer.clone(), "user-1".to_string()),
            Default::default(),
        ),
        metadata: Default::default(),
    };
    h.runtime
        .create_session(
            &session_id,
            &caller,
            "acme-support".to_string(),
            owner,
            SessionSeed {
                worker: Some(WorkerRef {
                    id: "w".to_string(),
                    url: Some(worker.url()),
                }),
                ..Default::default()
            },
        )
        .await
        .expect("the session opens");

    let events = drain(&h, &session_id, "acme-support", "hi", |e| {
        matches!(e, EventPayload::TurnCompleted(_))
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the session's own address decides: {events:#?}"
    );
    assert!(worker.calls() > 0, "decisions reach the brought address");
    assert_eq!(h.model.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_declared_engine_agent_ignores_the_default_worker() {
    let worker = echo_worker().await;
    let h = start_workers(
        BTreeMap::from([("assistant".to_string(), engine_hosted("claude"))]),
        BTreeMap::from([("w".to_string(), block(&worker.url()))]),
        Some("w"),
    )
    .await;

    let events = turn_completed(&h, "assistant", "hi").await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "{events:#?}"
    );
    assert_eq!(worker.calls(), 0, "declared hosting wins over the default");
}

#[tokio::test]
async fn a_session_opened_with_its_own_config_runs_in_engine() {
    let h = start(BTreeMap::new()).await;
    let session_id = uuid::Uuid::now_v7().to_string();
    let caller = Caller::System {
        tenant_id: TENANT.to_string(),
    };
    let owner = SessionOwner {
        tenant_id: TENANT.to_string(),
        requester: Requester::new(
            Subject::new(h.issuer.clone(), "user-1".to_string()),
            Default::default(),
        ),
        metadata: Default::default(),
    };
    let created = h
        .runtime
        .create_session(
            &session_id,
            &caller,
            "ad-hoc".to_string(),
            owner,
            SessionSeed {
                agent: Some(AgentConfigPatch {
                    llm: Some(Some("claude".to_string())),
                    model: Some("stub-model".to_string()),
                    system: Some(Some("Be brief.".to_string())),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("the session opens");
    assert!(created);

    let events = drain(&h, &session_id, "ad-hoc", "hi", |e| {
        matches!(e, EventPayload::TurnCompleted(_))
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the inline config runs the turn: {events:#?}"
    );

    let seen = h.model.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "one model call");
    let roles: Vec<_> = seen[0].messages.iter().map(|m| &m.role).collect();
    assert!(
        matches!(roles[..], [Role::System, Role::User]),
        "the inline `system` leads the prompt; got {roles:?}"
    );
}

#[tokio::test]
async fn engine_hosted_and_worker_hosted_agents_share_a_tenant() {
    let worker = echo_worker().await;
    let h = start_workers(
        BTreeMap::from([
            ("assistant".to_string(), engine_hosted("claude")),
            ("triage".to_string(), worker_hosted("claude")),
        ]),
        workers(&worker.url()),
        None,
    )
    .await;

    turn(&h, "assistant", "hi").await;
    assert_eq!(
        worker.calls(),
        0,
        "the engine-hosted agent never touches the worker"
    );

    turn(&h, "triage", "hi").await;
    assert!(worker.calls() > 0, "the worker-hosted agent is pushed");
}

struct StubWorker {
    addr: std::net::SocketAddr,
    seen: Arc<Mutex<Vec<serde_json::Value>>>,
    _handle: tokio::task::JoinHandle<()>,
}

impl StubWorker {
    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn url(&self) -> String {
        format!("http://{}/agent", self.addr)
    }

    fn request(&self, trigger: &str) -> Option<serde_json::Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .find(|r| r["trigger"]["type"] == trigger)
            .cloned()
    }
}

async fn echo_worker() -> StubWorker {
    use axum::routing::post;
    use axum::{Json, Router};

    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();
    let app = Router::new().route(
        "/agent",
        post(move |Json(req): Json<serde_json::Value>| {
            let recorder = recorder.clone();
            async move {
                recorder.lock().unwrap().push(req.clone());
                Json(req["proposed"].clone())
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    StubWorker {
        addr,
        seen,
        _handle: handle,
    }
}

async fn configuring_worker(agent: AgentConfig) -> StubWorker {
    use axum::routing::post;
    use axum::{Json, Router};

    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();
    let agent = serde_json::to_value(&agent).unwrap();
    let app = Router::new().route(
        "/agent",
        post(move |Json(req): Json<serde_json::Value>| {
            let recorder = recorder.clone();
            let agent = agent.clone();
            async move {
                recorder.lock().unwrap().push(req.clone());
                Json(match req["trigger"]["type"] == "session.start" {
                    true => serde_json::json!({ "agent": agent }),
                    false => req["proposed"].clone(),
                })
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    StubWorker {
        addr,
        seen,
        _handle: handle,
    }
}

async fn broken_worker(status: u16, body: &'static str) -> StubWorker {
    use axum::http::{header, StatusCode};
    use axum::routing::post;
    use axum::Router;

    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();
    let app = Router::new().route(
        "/agent",
        post(move |axum::Json(req): axum::Json<serde_json::Value>| {
            let recorder = recorder.clone();
            async move {
                recorder.lock().unwrap().push(req);
                (
                    StatusCode::from_u16(status).unwrap(),
                    [(header::CONTENT_TYPE, "application/json")],
                    body,
                )
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    StubWorker {
        addr,
        seen,
        _handle: handle,
    }
}

async fn events_from(status: u16, body: &'static str) -> Vec<EventPayload> {
    let worker = broken_worker(status, body).await;
    let h = start_workers(
        BTreeMap::from([("triage".to_string(), worker_hosted("claude"))]),
        workers(&worker.url()),
        None,
    )
    .await;
    turn(&h, "triage", "hi").await
}

async fn failure_from(status: u16, body: &'static str) -> DecisionErrored {
    let events = events_from(status, body).await;
    events
        .iter()
        .find_map(|e| match e {
            EventPayload::DecisionErrored(f) => Some(f.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the decision fails: {events:#?}"))
}

#[tokio::test]
async fn a_worker_error_body_reaches_the_decision_error() {
    let failed = failure_from(400, r#"{"error":"ANTHROPIC_API_KEY is not set"}"#).await;
    assert!(
        failed
            .error
            .message
            .contains("ANTHROPIC_API_KEY is not set"),
        "the worker's own message comes through; got {}",
        failed.error.message
    );
    assert!(
        failed.error.message.contains("400"),
        "and the status it came with; got {}",
        failed.error.message
    );
    assert_eq!(failed.error.detail.as_ref().unwrap()["status"], 400);
}

#[tokio::test]
async fn an_error_shaped_body_is_reported_as_the_workers_error() {
    let failed = failure_from(200, r#"{"error":"llm block `claud` is not configured"}"#).await;
    assert!(
        failed
            .error
            .message
            .contains("llm block `claud` is not configured"),
        "got {}",
        failed.error.message
    );
    assert!(
        !failed.error.message.contains("invalid decision response"),
        "an error body is the worker's failure, not a parse failure; got {}",
        failed.error.message
    );
}

#[tokio::test]
async fn a_malformed_decision_names_the_field_that_failed() {
    let failed = failure_from(
        200,
        r#"{"messages":[],"actions":[{"type":"llm.call","model":17}]}"#,
    )
    .await;
    assert!(
        failed.error.message.contains("invalid type") || failed.error.message.contains("expected"),
        "the error says what was wrong; got {}",
        failed.error.message
    );
    assert!(
        failed.error.message.contains("17"),
        "and quotes the value that was wrong, as Stripe quotes `cus_123`; got {}",
        failed.error.message
    );
    assert!(!failed.retryable, "the same bytes parse the same way");
    assert_eq!(failed.error.param.as_deref(), Some("actions[0]"));
    assert!(
        !failed.error.message.contains("{"),
        "the raw body is never quoted into the message; got {}",
        failed.error.message
    );
    assert!(
        failed.error.detail.is_none(),
        "nor into the event that is persisted and streamed; got {:?}",
        failed.error.detail
    );
}

#[tokio::test]
async fn the_turn_terminal_carries_the_failure_code() {
    let worker = broken_worker(
        200,
        r#"{"messages":[],"actions":[{"type":"llm.call","model":17}]}"#,
    )
    .await;
    let h = start_workers(
        BTreeMap::from([("triage".to_string(), worker_hosted("claude"))]),
        workers(&worker.url()),
        None,
    )
    .await;
    let events = turn_completed(&h, "triage", "hi").await;
    let completed = events
        .iter()
        .find_map(|e| match e {
            EventPayload::TurnCompleted(t) => Some(t),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the turn ends: {events:#?}"));

    assert_eq!(
        completed.error.as_ref().unwrap().code,
        ErrorCode::InvalidResponse
    );
    assert_eq!(
        completed.error.as_ref().unwrap().param.as_deref(),
        Some("actions[0]")
    );
    assert!(
        completed
            .error
            .as_ref()
            .is_some_and(|e| e.message.contains("invalid decision response")),
        "the sentence still rides along; got {:?}",
        completed.error
    );
}

#[tokio::test]
async fn an_unknown_llm_block_names_the_blocks_that_exist() {
    let failed = failure_from(
        200,
        r#"{"messages":[],"actions":[{"type":"llm.call","llm":"claud","model":"m"}]}"#,
    )
    .await;
    assert!(
        failed.error.message.contains("claud") && failed.error.message.contains("claude"),
        "the error names what was asked for and what exists; got {}",
        failed.error.message
    );
    assert_eq!(failed.error.param.as_deref(), Some("llm"));
    let detail = failed.error.detail.as_ref().expect("a structured detail");
    assert_eq!(detail["reason"], "unknown_llm");
    assert_eq!(detail["name"], "claud");
}

#[tokio::test]
async fn an_agent_that_delegates_everything_gets_no_seeded_config() {
    use axum::routing::post;
    use axum::{Json, Router};

    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();
    let app = Router::new().route(
        "/agent",
        post(move |Json(req): Json<serde_json::Value>| {
            let recorder = recorder.clone();
            async move {
                recorder.lock().unwrap().push(req.clone());
                if req["trigger"]["type"] == "session.start" {
                    return Json(serde_json::json!({
                        "agent": { "llm": "claude", "model": "stub-model", "system": "Be brief." }
                    }));
                }
                Json(req["proposed"].clone())
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let h = start_workers(
        BTreeMap::from([("reggu".to_string(), unconfigured_worker())]),
        workers(&format!("http://{addr}/agent")),
        None,
    )
    .await;
    let events = turn(&h, "reggu", "hi").await;

    let requests = seen.lock().unwrap();
    let start = requests
        .iter()
        .find(|r| r["trigger"]["type"] == "session.start")
        .expect("the worker sees session.start");
    assert!(
        start["proposed"]["agent"].is_null(),
        "nothing declared ⇒ nothing seeded; got {}",
        start["proposed"]
    );

    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the worker's own config runs the turn: {events:#?}"
    );
    assert_eq!(h.model.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_worker_sees_the_declared_config_as_its_start_proposal() {
    let worker = echo_worker().await;
    let h = start_workers(
        BTreeMap::from([("triage".to_string(), worker_hosted("claude"))]),
        workers(&worker.url()),
        None,
    )
    .await;
    let events = turn(&h, "triage", "hi").await;

    let start = worker
        .request("session.start")
        .expect("the worker sees session.start");
    assert_eq!(
        start["proposed"]["agent"]["model"], "stub-model",
        "the declared config arrives as the start proposal"
    );
    assert_eq!(start["proposed"]["agent"]["llm"], "claude");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the echo worker completes the turn: {events:#?}"
    );
    assert_eq!(h.model.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_subagent_call_runs_its_branch_with_the_message() {
    let h = start(team(delegating(None))).await;

    let events = turn(&h, "boss", "hi").await;

    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::SubagentStarted(_))),
        "the child session starts: {events:#?}"
    );
    let completed = events
        .iter()
        .find_map(|e| match e {
            EventPayload::TurnCompleted(t) => Some(t),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the subagent folds back and the turn completes: {events:#?}"));
    assert_eq!(completed.turn_calls.subagent.count, 1);
    assert_eq!(
        completed.turn_calls.llm.count, 3,
        "the subagent's model call runs on a branch of the turn"
    );
    assert!(
        h.model
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.messages.iter().any(|m| m
                .content
                .as_ref()
                .map(PromptContent::text_owned)
                .as_deref()
                == Some("do it"))),
        "the child is prompted with the delegating message"
    );
}

async fn until(
    h: &Harness,
    session_id: &str,
    stop: impl Fn(&EventPayload) -> bool,
) -> Vec<EventPayload> {
    let mut events = h
        .runtime
        .stream(
            SessionSubscriptionSpec {
                session_id: session_id.to_string(),
                caller: Caller::System {
                    tenant_id: TENANT.to_string(),
                },
                scope: SubscriptionScope::All,
            },
            Some(Seq(0)),
        )
        .await
        .expect("streams");
    let mut seen = Vec::new();
    let found = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            let hit = stop(&event.payload);
            seen.push(event.payload);
            if hit {
                return;
            }
        }
    })
    .await;
    assert!(found.is_ok(), "the event never came: {seen:#?}");
    seen
}

#[tokio::test]
async fn cancel_ends_the_run_and_its_subagents_runs_and_keeps_the_session() {
    let h = start(team(delegating(None))).await;
    *h.model.stall.lock().unwrap() = Some("do it".to_string());
    let parent = uuid::Uuid::now_v7().to_string();
    let send = |text: &str| HandleClientInput {
        session_id: parent.clone(),
        caller: Caller::System {
            tenant_id: TENANT.to_string(),
        },
        agent: None,
        worker: None,
        owner: SessionOwner {
            tenant_id: TENANT.to_string(),
            requester: Requester::new(
                Subject::new(h.issuer.clone(), "user-1".to_string()),
                Default::default(),
            ),
            metadata: Default::default(),
        },
        input: ClientInput::Message {
            agent_id: "boss".to_string(),
            turn_id: None,
            message: DraftMessage {
                id: None,
                role: Role::User,
                content: Some(Content::Text(text.to_string())),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning: None,
            },
            stream: false,
            queue: Default::default(),
        },
        span: SpanContext::root(),
    };
    h.runtime
        .handle_client_input(send("hi"))
        .await
        .expect("the input is accepted");
    let started = until(&h, &parent, |e| {
        matches!(e, EventPayload::SubagentStarted(_))
    })
    .await;
    let child = started
        .iter()
        .find_map(|e| match e {
            EventPayload::SubagentRequested(r) => Some(r.session_id.clone()),
            _ => None,
        })
        .expect("a child was asked for");

    h.runtime
        .cancel_session(
            parent.clone(),
            Caller::System {
                tenant_id: TENANT.to_string(),
            },
            false,
            SpanContext::root(),
        )
        .await
        .expect("the cancel is accepted");

    let ended = until(&h, &parent, |e| matches!(e, EventPayload::TurnCompleted(_))).await;
    let error = ended.iter().find_map(|e| match e {
        EventPayload::TurnCompleted(t) => t.error.clone(),
        _ => None,
    });
    assert_eq!(error.map(|e| e.code), Some(ErrorCode::Cancelled));
    assert!(
        ended
            .iter()
            .any(|e| matches!(e, EventPayload::BranchFinished(b) if b.id == child)),
        "the cancel ends the subagent's run: {ended:#?}"
    );

    *h.model.stall.lock().unwrap() = None;
    let next = h
        .runtime
        .handle_client_input(send("again"))
        .await
        .expect("the session takes a new message");
    let completed = until(
        &h,
        &parent,
        |e| matches!(e, EventPayload::TurnCompleted(t) if t.turn_id == next.turn_id),
    )
    .await;
    assert!(completed.iter().any(|e| matches!(
        e,
        EventPayload::TurnCompleted(t) if t.turn_id == next.turn_id && t.error.is_none()
    )));
}

#[tokio::test]
async fn a_deferred_subagent_is_delegated_through_call_tool() {
    let boss = AgentConfig {
        subagents: vec![helper(Some(true))],
        ..delegating(None)
    };
    let h = start(team(boss)).await;
    h.model.script.lock().unwrap().push(ToolCall {
        id: "tc-1".to_string(),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: "call_tool".to_string(),
            arguments: r#"{"name":"helper","arguments":{"message":"do it"}}"#.to_string(),
        },
    });

    let events = turn(&h, "boss", "hi").await;

    {
        let seen = h.model.seen.lock().unwrap();
        let offered: Vec<&str> = seen[0]
            .tools
            .as_ref()
            .expect("tools offered")
            .iter()
            .filter(|t| !t.defer)
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            offered,
            ["subagent_wait", "tool_search", "call_tool"],
            "the deferred subagent tool stays out of the request"
        );
        assert!(
            seen.iter().any(|r| r.messages.iter().any(|m| m
                .content
                .as_ref()
                .map(PromptContent::text_owned)
                .as_deref()
                == Some("do it"))),
            "the child is prompted with the inner message"
        );
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::SubagentStarted(_))),
        "the call_tool becomes a subagent call: {events:#?}"
    );
    let folded = events
        .iter()
        .find_map(|e| match e {
            EventPayload::NewMessage(n)
                if n.message.tool_call_id.as_deref() == Some("tc-1")
                    && n.message.role == Role::Tool =>
            {
                Some(&n.message)
            }
            _ => None,
        })
        .expect("the subagent folds back under the model's call id");
    assert_eq!(
        folded.name.as_deref(),
        Some("helper"),
        "the record reads as a direct subagent call's"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the turn completes: {events:#?}"
    );
}

fn spawns(events: &[EventPayload]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            EventPayload::SubagentRequested(r) => Some((r.id.clone(), r.session_id.clone())),
            _ => None,
        })
        .collect()
}

fn subagent_answers(events: &[EventPayload]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            EventPayload::NewMessage(n) if n.message.role == Role::Tool => n
                .message
                .content
                .as_ref()
                .and_then(Content::text)
                .map(str::to_string),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_subagent_call_continues_the_session_its_answer_named() {
    let h = start(team(delegating(None))).await;
    *h.model.follow_up.lock().unwrap() = Some("helper".to_string());

    let events = turn(&h, "boss", "hi").await;

    let spawned = spawns(&events);
    assert_eq!(spawned.len(), 2, "two calls: {events:#?}");
    assert_ne!(spawned[0].0, spawned[1].0, "each call is its own effect");
    assert_eq!(
        spawned[0].1, spawned[1].1,
        "the second call reaches the session the first answer named"
    );

    let answers = subagent_answers(&events);
    assert_eq!(answers.len(), 2, "both calls answer: {answers:#?}");
    for answer in &answers {
        let value: serde_json::Value = serde_json::from_str(answer)
            .unwrap_or_else(|e| panic!("the answer is a JSON object: {answer} ({e})"));
        assert_eq!(value["session"], spawned[0].1);
        assert_eq!(value["result"], "hello from the engine");
    }

    let seen = h.model.seen.lock().unwrap();
    let both = seen.iter().any(|r| {
        let said: Vec<String> = r
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .filter_map(|m| m.content.as_ref().map(PromptContent::text_owned))
            .collect();
        said.iter().any(|t| t == "do it") && said.iter().any(|t| t == "again")
    });
    assert!(both, "the child's second turn sees the first exchange");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the turn completes: {events:#?}"
    );
}

#[tokio::test]
async fn a_session_this_agent_never_delegated_to_is_a_tool_error() {
    let h = start(team(delegating(None))).await;
    h.model.script.lock().unwrap().push(ToolCall {
        id: "tc-1".to_string(),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: "helper".to_string(),
            arguments: r#"{"message":"do it","session":"not-my-child"}"#.to_string(),
        },
    });

    let events = turn(&h, "boss", "hi").await;

    let answers = subagent_answers(&events);
    assert!(
        answers
            .iter()
            .any(|a| a.contains("names no session this agent delegated to")),
        "the resume is refused as the call's result: {answers:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the turn completes: {events:#?}"
    );
}

#[tokio::test]
async fn a_session_of_another_agent_is_a_tool_error() {
    let mut boss = delegating(None);
    boss.subagents.push(Subagent {
        id: "other".to_string(),
        description: "Does other work.".to_string(),
        defer: None,
        prefix: None,
        mode: None,
        branch: None,
    });
    let mut agents = team(boss);
    agents.insert("other".to_string(), engine_hosted("claude"));
    let h = start(agents).await;
    *h.model.follow_up.lock().unwrap() = Some("other".to_string());

    let events = turn(&h, "boss", "hi").await;

    let answers = subagent_answers(&events);
    assert!(
        answers
            .iter()
            .any(|a| a.contains("is a session of `helper`, not of `other`")),
        "a session answers only as its own agent: {answers:#?}"
    );
}

fn single() -> Option<SubagentTools> {
    Some(SubagentTools {
        strategy: substructure_host::protocol::SubagentToolsStrategy::Single,
        wait: None,
    })
}

fn offered(h: &Harness) -> Vec<String> {
    h.model.seen.lock().unwrap()[0]
        .tools
        .as_ref()
        .map(|tools| {
            tools
                .iter()
                .filter(|t| !t.defer)
                .map(|t| t.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn the_single_strategy_offers_one_subagent_tool_that_delegates() {
    let h = start(team(delegating(single()))).await;
    h.model.script.lock().unwrap().push(ToolCall {
        id: "tc-1".to_string(),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: "subagent".to_string(),
            arguments: r#"{"agent":"helper","message":"do it"}"#.to_string(),
        },
    });

    let events = turn(&h, "boss", "hi").await;

    assert_eq!(
        offered(&h),
        ["subagent", "subagent_wait"],
        "one tool stands for every subagent"
    );
    assert_eq!(spawns(&events).len(), 1, "the call delegates: {events:#?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::SubagentStarted(_))),
        "the child session starts: {events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the turn completes: {events:#?}"
    );
}

#[tokio::test]
async fn the_single_tool_continues_the_session_it_named() {
    let h = start(team(delegating(single()))).await;
    *h.model.follow_up.lock().unwrap() = Some("subagent".to_string());
    h.model.script.lock().unwrap().push(ToolCall {
        id: "tc-1".to_string(),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: "subagent".to_string(),
            arguments: r#"{"agent":"helper","message":"do it"}"#.to_string(),
        },
    });

    let events = turn(&h, "boss", "hi").await;

    let spawned = spawns(&events);
    assert_eq!(spawned.len(), 2, "two calls: {events:#?}");
    assert_eq!(
        spawned[0].1, spawned[1].1,
        "the second call reaches the same child"
    );
}

#[tokio::test]
async fn an_unknown_agent_answers_with_the_tools_schema() {
    let h = start(team(delegating(single()))).await;
    h.model.script.lock().unwrap().push(ToolCall {
        id: "tc-1".to_string(),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: "subagent".to_string(),
            arguments: r#"{"agent":"nobody","message":"do it"}"#.to_string(),
        },
    });

    let events = turn(&h, "boss", "hi").await;

    assert!(spawns(&events).is_empty(), "nothing delegates: {events:#?}");
    let answers = subagent_answers(&events);
    assert!(
        answers.iter().any(|a| a.contains("helper")),
        "the fault lists the agents it offers: {answers:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the turn completes: {events:#?}"
    );
}

#[tokio::test]
async fn a_deferred_single_tool_is_delegated_through_call_tool() {
    let mut boss = delegating(single());
    boss.defer_tools = Some(Default::default());
    let h = start(team(boss)).await;
    h.model.script.lock().unwrap().push(ToolCall {
        id: "tc-1".to_string(),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: "call_tool".to_string(),
            arguments: r#"{"name":"subagent","arguments":{"agent":"helper","message":"do it"}}"#
                .to_string(),
        },
    });

    let events = turn(&h, "boss", "hi").await;

    assert_eq!(
        offered(&h),
        ["tool_search", "call_tool"],
        "the deferred subagent tool stays out of the request"
    );
    assert_eq!(
        spawns(&events).len(),
        1,
        "the call_tool becomes a subagent call: {events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the turn completes: {events:#?}"
    );
}

#[tokio::test]
async fn a_depth_limit_of_zero_keeps_the_subagent_tool_off_the_list() {
    for tools in [None, single()] {
        let boss = AgentConfig {
            max_subagent_depth: Some(0),
            ..delegating(tools)
        };
        let h = start(team(boss)).await;

        let events = turn(&h, "boss", "hi").await;

        assert!(
            h.model
                .seen
                .lock()
                .unwrap()
                .iter()
                .all(|r| r.tools.is_none()),
            "the model is never offered the subagent tool"
        );
        assert!(spawns(&events).is_empty(), "no child spawns: {events:#?}");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, EventPayload::SubagentStarted(_))),
            "no child starts: {events:#?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
            "the turn completes without delegating: {events:#?}"
        );
    }
}

fn client_message(agent_id: &str, text: &str) -> ClientInput {
    ClientInput::Message {
        agent_id: agent_id.to_string(),
        turn_id: None,
        message: DraftMessage {
            id: None,
            role: Role::User,
            content: Some(Content::Text(text.to_string())),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning: None,
        },
        stream: true,
        queue: Default::default(),
    }
}

async fn started(h: &Harness, translated: bool) -> (ChannelContext, String, ag_ui_run::Turn) {
    let ctx = ChannelContext::new(h.runtime.clone(), CancellationToken::new());
    let session_id = uuid::Uuid::now_v7().to_string();
    let turn = ag_ui_run::start(
        &ctx,
        HandleClientInput {
            session_id: session_id.clone(),
            caller: Caller::System {
                tenant_id: TENANT.to_string(),
            },
            owner: SessionOwner {
                tenant_id: TENANT.to_string(),
                requester: Requester::private(Subject::new(Issuer::cli(), "local".to_string())),
                metadata: Default::default(),
            },
            input: client_message("assistant", "hi"),
            agent: None,
            worker: None,
            span: SpanContext::root().child("test_start"),
        },
        translated,
    )
    .await
    .expect("the turn starts");
    (ctx, session_id, turn)
}

#[tokio::test]
async fn a_started_turn_ends_its_own_stream() {
    let h = start(BTreeMap::from([(
        "assistant".to_string(),
        engine_hosted("claude"),
    )]))
    .await;
    let (_ctx, _session_id, turn) = started(&h, false).await;
    assert!(
        turn.deltas.is_none(),
        "a reader of engine events subscribes to no token deltas"
    );

    let mut events = turn.events;
    let mut seen = Vec::new();
    let drained = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            seen.push(event.payload);
        }
    })
    .await;

    assert!(drained.is_ok(), "the stream did not close: {seen:#?}");
    assert!(
        seen.iter()
            .any(|e| matches!(e, EventPayload::TurnCompleted(_))),
        "the turn completed on the stream: {seen:#?}"
    );
}

#[tokio::test]
async fn a_started_turn_translates_to_a_finished_run() {
    let h = start(BTreeMap::from([(
        "assistant".to_string(),
        engine_hosted("claude"),
    )]))
    .await;
    let (ctx, session_id, turn) = started(&h, true).await;
    let deltas = turn
        .deltas
        .expect("a translated reader subscribes to deltas");

    let mut out = run_ag_ui_translation(
        turn.events,
        deltas,
        session_id,
        turn.turn_id,
        ctx.shutdown.clone(),
    );
    let mut seen: Vec<AgUiEvent> = Vec::new();
    let drained = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(event) = out.recv().await {
            seen.push(event);
        }
    })
    .await;

    assert!(drained.is_ok(), "the stream did not close: {seen:#?}");
    assert!(
        matches!(seen.first(), Some(AgUiEvent::RunStarted { .. })),
        "a run opens with RunStarted: {seen:#?}"
    );
    assert!(
        matches!(seen.last(), Some(AgUiEvent::RunFinished { .. })),
        "and ends with RunFinished: {seen:#?}"
    );
}

fn looking() -> AgentEntry {
    AgentEntry {
        config: Some(AgentConfig {
            tools: vec![AgentTool {
                name: "look".to_string(),
                description: "Looks.".to_string(),
                input: None,
                output: None,
                handler: Some(Handler::Client),
                defer: None,
            }],
            ..config("claude")
        }),
        hosting: Hosting::Engine,
        events: None,
    }
}

fn tool_answer() -> ClientInput {
    ClientInput::ToolResult {
        id: "tc-1".to_string(),
        attempt: None,
        result: Some(serde_json::json!({"content": [{"type": "text", "text": "seen"}]})),
        content: None,
        structured_content: None,
        is_error: false,
    }
}

fn input(h: &Harness, session_id: &str, input: ClientInput) -> HandleClientInput {
    HandleClientInput {
        session_id: session_id.to_string(),
        caller: Caller::System {
            tenant_id: TENANT.to_string(),
        },
        owner: SessionOwner {
            tenant_id: TENANT.to_string(),
            requester: Requester::new(
                Subject::new(h.issuer.clone(), "user-1".to_string()),
                Default::default(),
            ),
            metadata: Default::default(),
        },
        input,
        agent: None,
        worker: None,
        span: SpanContext::root(),
    }
}

#[tokio::test]
async fn a_joined_message_reaches_the_running_turns_next_model_call() {
    let h = start(BTreeMap::from([("assistant".to_string(), looking())])).await;
    let session_id = uuid::Uuid::now_v7().to_string();
    let running = h
        .runtime
        .handle_client_input(input(&h, &session_id, client_message("assistant", "hi")))
        .await
        .expect("the turn starts");
    until(&h, &session_id, |e| {
        matches!(e, EventPayload::ToolCallRequested(_))
    })
    .await;

    let ClientInput::Message { message, .. } = client_message("assistant", "make it blue") else {
        unreachable!()
    };
    let joined = h
        .runtime
        .handle_client_input(input(
            &h,
            &session_id,
            ClientInput::Message {
                agent_id: "assistant".to_string(),
                turn_id: None,
                message,
                stream: false,
                queue: QueueMode::Join,
            },
        ))
        .await
        .expect("a join mid-turn is accepted");
    assert_eq!(
        (joined.turn_id.as_str(), joined.queued),
        (running.turn_id.as_str(), false),
        "the message joins the running turn"
    );
    let next = joined
        .next_turn_id
        .clone()
        .expect("the reply names the turn the message opens if the running turn ends first");

    h.runtime
        .handle_client_input(input(&h, &session_id, tool_answer()))
        .await
        .expect("the tool settles");
    let events = until(&h, &session_id, |e| {
        matches!(e, EventPayload::TurnCompleted(_))
    })
    .await;

    let started = events
        .iter()
        .filter(|e| matches!(e, EventPayload::TurnStarted(_)))
        .count();
    assert_eq!(started, 1, "no turn starts for the joined message");
    assert!(
        events.iter().any(|e| matches!(e,
            EventPayload::TurnJoined(j) if j.turn_id == running.turn_id && j.next_turn_id.as_deref() == Some(next.as_str()))),
        "the client hears that the message joined"
    );
    let seen = h.model.seen.lock().unwrap();
    assert_eq!(
        seen.len(),
        2,
        "the tool's answer and the message go in one call"
    );
    let roles: Vec<_> = seen[1].messages.iter().map(|m| &m.role).collect();
    assert!(
        matches!(
            roles[..],
            [
                Role::System,
                Role::User,
                Role::Assistant,
                Role::Tool,
                Role::User
            ]
        ),
        "{roles:?}"
    );
    let last = seen[1].messages.last().and_then(|m| m.content.as_ref());
    assert_eq!(
        last.map(PromptContent::text_owned).as_deref(),
        Some("make it blue")
    );
}

async fn messaging_worker(target: &str, text: &str) -> StubWorker {
    use axum::routing::post;
    use axum::{Json, Router};

    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();
    let send = serde_json::json!({
        "type": "message.send",
        "session_id": target,
        "message": DraftMessage {
            id: None,
            role: Role::User,
            content: Some(Content::Text(text.to_string())),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning: None,
        },
    });
    let app = Router::new().route(
        "/agent",
        post(move |Json(req): Json<serde_json::Value>| {
            let recorder = recorder.clone();
            let send = send.clone();
            async move {
                recorder.lock().unwrap().push(req.clone());
                let mut proposed = req["proposed"].clone();
                let trigger = req["trigger"]["type"].as_str().unwrap_or_default();
                if trigger.starts_with("client.message") {
                    let mut actions = proposed["actions"].as_array().cloned().unwrap_or_default();
                    actions.push(send);
                    proposed["actions"] = serde_json::Value::Array(actions);
                }
                Json(proposed)
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    StubWorker {
        addr,
        seen,
        _handle: handle,
    }
}

#[tokio::test]
async fn a_session_message_joins_the_targets_running_turn() {
    let target = uuid::Uuid::now_v7().to_string();
    let worker = messaging_worker(&target, "from A").await;
    let h = start_workers(
        BTreeMap::from([
            ("assistant".to_string(), looking()),
            ("sender".to_string(), worker_hosted("claude")),
        ]),
        workers(&worker.url()),
        None,
    )
    .await;
    h.runtime
        .handle_client_input(input(&h, &target, client_message("assistant", "hi")))
        .await
        .expect("the turn starts");
    until(&h, &target, |e| {
        matches!(e, EventPayload::ToolCallRequested(_))
    })
    .await;

    turn_completed(&h, "sender", "tell the assistant").await;
    h.runtime.settled().await;

    h.runtime
        .handle_client_input(input(&h, &target, tool_answer()))
        .await
        .expect("the tool settles");
    until(&h, &target, |e| matches!(e, EventPayload::TurnCompleted(_))).await;

    let text = |m: &substructure_host::protocol::PromptMessage| {
        m.content.as_ref().map(PromptContent::text_owned)
    };
    let seen = h.model.seen.lock().unwrap();
    let joined = seen.iter().find(|r| {
        r.messages
            .iter()
            .any(|m| m.role == Role::User && text(m).as_deref() == Some("from A"))
    });
    let joined = joined.unwrap_or_else(|| panic!("A's message never reached B's model: {seen:#?}"));
    let roles: Vec<_> = joined.messages.iter().map(|m| &m.role).collect();
    assert!(
        matches!(
            roles[..],
            [
                Role::System,
                Role::User,
                Role::Assistant,
                Role::Tool,
                Role::User
            ]
        ),
        "the message joins B's turn after the tool's answer: {roles:?}"
    );
}
