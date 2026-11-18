use std::sync::Arc;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::runtime::executor::{settled, spawn_bounded_executors, ExecutorPool};
use crate::runtime::inbox::Inbox;
use crate::runtime::queue::{Queue, SUBAGENT};
use crate::runtime::session::command::{CommandPayload, Outcome};
use crate::runtime::session::state::EffectKind;
use crate::runtime::span::SpanContext;
use crate::runtime::worker::AgentDirectory;

use super::SubagentTask;

pub fn spawn_subagent_task_executor(
    store: Arc<dyn Inbox>,
    agents: Arc<dyn AgentDirectory>,
    queue: Arc<dyn Queue<SubagentTask>>,
    pool: ExecutorPool,
    cancel: CancellationToken,
) -> Vec<JoinHandle<()>> {
    let inner = store.clone();
    spawn_bounded_executors(store, queue, SUBAGENT, pool, cancel, move |task, span| {
        let store = inner.clone();
        let agents = agents.clone();
        async move { handle_task(store.as_ref(), agents.as_ref(), task, span).await }
    })
}

/// Resolves a subagent's agent: the parent's branch starts with its config,
/// or with none for its worker to give.
async fn handle_task(
    store: &dyn Inbox,
    agents: &dyn AgentDirectory,
    task: SubagentTask,
    span: SpanContext,
) -> Result<(), String> {
    let config = agents
        .tenant(&task.tenant_id)
        .await
        .agent(&task.agent_id)
        .and_then(|entry| entry.config.clone());
    let command = CommandPayload::settle(
        EffectKind::Subagent,
        task.tool_call_id.clone(),
        Some(task.attempt),
        Outcome::Agent {
            config: config.map(Box::new),
        },
    );
    settled(
        store,
        &task.tenant_id,
        &task.parent_session_id,
        command,
        span.child("subagent_resolved"),
    )
    .await
}
