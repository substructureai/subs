use crate::cx::Cx;
use crate::ids::Ids;
use crate::prompts::errors;
use rust_decimal::Decimal;
use uuid::Uuid;

use super::{decision_queued, fail, mismatched, void_events, KindSpec, Outcome, SettleError};
use crate::command::SessionError;
use crate::decision::{BranchConfig, Trigger};
use crate::events::*;
use crate::protocol::{
    Content, DraftMessage, EffectStatus, ErrorCode, ErrorInfo, RetryPolicy, Role, SpawnMode,
    SubagentBranch, SubagentMode, Usage,
};
use crate::state::{json_to_string, BranchId, EffectKind, SessionState};
use crate::Caller;

pub use crate::prompts::answers::DETACHED_STARTED;

pub struct SubagentSpec;

impl KindSpec for SubagentSpec {
    fn kind(&self) -> EffectKind {
        EffectKind::Subagent
    }

    fn voids_when_running(&self) -> bool {
        true
    }

    fn settle(&self, state: &Cx<'_>, id: &str, outcome: Outcome) -> Vec<EventPayload> {
        match outcome {
            Outcome::SubagentStarted => {
                let mut events = vec![EventPayload::SubagentStarted(SubagentStarted {
                    node: None,
                    id: id.to_string(),
                })];
                if let Some(sa) = state
                    .subagent(id)
                    .filter(|sa| sa.mode == SpawnMode::Detached)
                {
                    events.push(decision_queued(
                        state.ids(),
                        Trigger::SubagentFinished {
                            id: id.to_string(),
                            ok: true,
                            session_id: sa.session_id.clone(),
                            agent_id: sa.agent_id.clone(),
                            result: Some(DETACHED_STARTED.to_string()),
                            error: None,
                        },
                    ));
                }
                events
            }
            Outcome::Error(e) => {
                let running = state
                    .tracking(EffectKind::Subagent, id)
                    .is_some_and(|t| t.status() == EffectStatus::Running);
                let Some(sa) = state.subagent(id).filter(|_| running) else {
                    return fail(self, state, id, &e);
                };
                let owned = state
                    .open_run(&BranchId::from(sa.session_id.as_str()))
                    .is_some_and(|b| b.subagent.as_deref() == Some(id));
                match owned {
                    true => state.finish_branch(
                        state.ids(),
                        &sa.session_id,
                        serde_json::Value::Null,
                        Some(e.error),
                    ),
                    false => state.subagent_branch_answer(
                        state.ids(),
                        id,
                        serde_json::Value::Null,
                        Some(e.error),
                    ),
                }
            }
            Outcome::Agent { .. } => Vec::new(),
            other => mismatched(self.kind(), &other),
        }
    }

    fn errored(&self, _state: &SessionState, id: &str, e: &SettleError) -> Option<EventPayload> {
        Some(EventPayload::SubagentErrored(SubagentErrored {
            node: None,
            id: id.to_string(),
            error: e.error.clone(),
            retryable: e.retryable,
        }))
    }

    fn terminal(&self, state: &Cx<'_>, id: &str, e: &SettleError) -> Vec<EventPayload> {
        let Some(sa) = state.subagent(id) else {
            return Vec::new();
        };
        vec![decision_queued(
            state.ids(),
            Trigger::SubagentFinished {
                id: id.to_string(),
                ok: false,
                session_id: sa.session_id.clone(),
                agent_id: sa.agent_id.clone(),
                result: None,
                error: Some(e.error.clone()),
            },
        )]
    }

    fn dispatch(&self, state: &Cx<'_>, id: &str) -> Vec<EventPayload> {
        if state.has_effect(EffectKind::Subagent, id) {
            vec![EventPayload::SubagentDispatched(SubagentDispatched {
                id: id.to_string(),
            })]
        } else {
            void_events(EffectKind::Subagent, id.to_string())
        }
    }

    fn retry(&self, state: &SessionState, id: &str) -> Vec<EventPayload> {
        let Some(effect) = state.effect(EffectKind::Subagent, id) else {
            return Vec::new();
        };
        let (t, Some(sa)) = (&effect.tracking, effect.subagent()) else {
            return Vec::new();
        };
        vec![EventPayload::SubagentRequested(SubagentRequested {
            node: None,
            id: id.to_string(),
            agent_id: sa.agent_id.clone(),
            session_id: sa.session_id.clone(),
            message: sa.message.clone(),
            retry: t.retry_policy.clone(),
            mode: sa.mode,
            branch: effect.branch.clone().into(),
            on_branch: sa.on_branch.clone(),
        })]
    }
}

const SPAWN_NAMESPACE: Uuid = Uuid::from_u128(0x7b5e_1f2a_3c4d_5e6f_8091_a2b3_c4d5_e6f7);

fn child_session_id(decision_id: &str, tool_call_id: &str) -> String {
    Uuid::new_v5(
        &SPAWN_NAMESPACE,
        format!("{decision_id}:{tool_call_id}").as_bytes(),
    )
    .to_string()
}

pub struct Spawn {
    pub tool_call_id: String,
    pub agent_id: String,
    pub session_id: Option<String>,
    pub message: Option<DraftMessage>,
    pub retry: RetryPolicy,
    pub decision_id: String,
    pub mode: Option<SpawnMode>,
    pub config: Option<Box<crate::protocol::AgentConfig>>,
}

pub fn request(
    state: &Cx<'_>,
    spawn: Spawn,
    caller: &Caller,
) -> Result<Vec<EventPayload>, SessionError> {
    SessionState::ensure_internal(caller)?;
    if state.has_effect(EffectKind::Subagent, &spawn.tool_call_id)
        || state
            .answer(EffectKind::Subagent, &spawn.tool_call_id)
            .is_some()
    {
        return Ok(Vec::new());
    }
    let session_id = spawn
        .session_id
        .clone()
        .unwrap_or_else(|| child_session_id(&spawn.decision_id, &spawn.tool_call_id));
    let answer = |error: ErrorInfo| {
        Ok(vec![decision_queued(
            state.ids(),
            Trigger::SubagentFinished {
                id: spawn.tool_call_id.clone(),
                ok: false,
                session_id: session_id.clone(),
                agent_id: spawn.agent_id.clone(),
                result: None,
                error: Some(error),
            },
        )])
    };
    let config = state.on(state.scope()).config().unwrap_or_default();
    let budget = state.on(&BranchId::MAIN).config().unwrap_or_default();
    if !budget.may_spawn_subagent(state.depth() + state.branch_depth(state.scope()) as u32) {
        let limit = budget.depth_limit();
        return answer(ErrorInfo::new(
            ErrorCode::BudgetExceeded,
            errors::subagent_depth(limit),
        ));
    }
    let requested = spawn.mode.unwrap_or_default();
    let mode = match config.subagent_mode(&spawn.agent_id) {
        None | Some(SubagentMode::Any) => requested,
        Some(SubagentMode::Blocking) => SpawnMode::Blocking,
        Some(SubagentMode::Detached) => SpawnMode::Detached,
    };
    if mode == SpawnMode::Detached && !state.scope().is_main() {
        return answer(ErrorInfo::new(
            ErrorCode::Unroutable,
            errors::DETACHED_ON_BRANCH.to_string(),
        ));
    }
    if let Some(named) = spawn.session_id.as_deref() {
        let key = BranchId::from(named);
        let Some(owner) = state.tree.stored(&key).and_then(|s| s.name) else {
            return answer(ErrorInfo::new(
                ErrorCode::Unroutable,
                errors::no_such_subagent_session(named),
            ));
        };
        if !spawn.agent_id.is_empty() && owner != spawn.agent_id {
            return answer(ErrorInfo::new(
                ErrorCode::Unroutable,
                errors::subagent_session_of(named, &owner, &spawn.agent_id),
            ));
        }
        let running = state.open_run(&key).is_some();
        let (mode, on_branch) = match (spawn.message.is_some(), running) {
            (true, true) => {
                return answer(ErrorInfo::new(
                    ErrorCode::Unroutable,
                    errors::subagent_busy(&owner),
                ))
            }
            (false, false) => {
                return answer(ErrorInfo::new(
                    ErrorCode::Unroutable,
                    errors::nothing_running(named),
                ))
            }
            (false, true) if mode == SpawnMode::Detached => {
                return answer(ErrorInfo::new(
                    ErrorCode::Unroutable,
                    errors::DETACHED_WAIT.to_string(),
                ))
            }
            (false, true) => (SpawnMode::Blocking, None),
            (true, false) => (
                mode,
                Some(SubagentOnBranch {
                    fork: false,
                    agent: BranchConfig::Inherit,
                }),
            ),
        };
        return Ok(vec![EventPayload::SubagentRequested(SubagentRequested {
            node: None,
            id: spawn.tool_call_id,
            agent_id: owner,
            session_id,
            message: spawn.message,
            retry: spawn.retry,
            mode,
            branch: state.scope().clone().into(),
            on_branch,
        })]);
    }
    let on_branch = match config.subagent_branch(&spawn.agent_id) {
        Some(SubagentBranch::Head) => Some(SubagentOnBranch {
            fork: true,
            agent: BranchConfig::Inherit,
        }),
        None | Some(SubagentBranch::Root) => Some(SubagentOnBranch {
            fork: false,
            agent: match spawn.config {
                Some(own) => BranchConfig::Config(own),
                None => BranchConfig::None,
            },
        }),
    };
    Ok(vec![EventPayload::SubagentRequested(SubagentRequested {
        node: None,
        id: spawn.tool_call_id,
        agent_id: spawn.agent_id,
        session_id,
        message: spawn.message,
        retry: spawn.retry,
        mode,
        branch: state.scope().clone().into(),
        on_branch,
    })])
}

impl SessionState {
    pub fn detached_answer(
        &self,
        ids: &Ids,
        session_id: &str,
        agent_id: &str,
        completed: SubagentTurnCompleted,
    ) -> Vec<EventPayload> {
        let notice = notice(session_id, agent_id, &completed);
        let mut events = vec![EventPayload::SubagentTurnCompleted(completed)];
        let (mut messages, mut sessions, notice_turn) = match self.queued_subagent_notice() {
            Some(prior) => {
                let queued = prior.decision_id.to_string();
                let held = (
                    prior.messages.to_vec(),
                    prior.sessions.to_vec(),
                    prior.turn_id.to_string(),
                );
                events.push(self.decision_dropped(&queued));
                held
            }
            None => (Vec::new(), Vec::new(), ids.next()),
        };
        messages.push(notice);
        sessions.push(session_id.to_string());
        events.push(decision_queued(
            ids,
            Trigger::SubagentNotice {
                messages,
                sessions,
                turn_id: notice_turn,
            },
        ));
        events
    }
}

impl crate::state::View {
    pub fn subagent_branch_answer(
        &self,
        ids: &Ids,
        call: &str,
        data: serde_json::Value,
        error: Option<ErrorInfo>,
    ) -> Vec<EventPayload> {
        let Some(sa) = self.spawned(call) else {
            return Vec::new();
        };
        let completed = SubagentTurnCompleted {
            node: None,
            id: call.to_string(),
            cost: Decimal::ZERO,
            token_usage: Usage::default(),
            data,
            turn_id: None,
            error,
        };
        if sa.mode == SpawnMode::Detached {
            return self.detached_answer(ids, &sa.session_id, &sa.agent_id, completed);
        }
        let finished = Trigger::SubagentFinished {
            id: call.to_string(),
            ok: completed.error.is_none(),
            session_id: sa.session_id.clone(),
            agent_id: sa.agent_id.clone(),
            result: completed
                .error
                .is_none()
                .then(|| json_to_string(&completed.data)),
            error: completed.error.clone(),
        };
        vec![
            EventPayload::SubagentTurnCompleted(completed),
            decision_queued(ids, finished),
        ]
    }
}

pub fn notice(session_id: &str, agent_id: &str, completed: &SubagentTurnCompleted) -> DraftMessage {
    let body = match &completed.error {
        Some(e) => e.message.clone(),
        None => json_to_string(&completed.data),
    };
    DraftMessage {
        id: None,
        role: Role::User,
        content: Some(Content::Text(crate::prompts::context::subagent_result(
            agent_id,
            session_id,
            completed.error.is_some(),
            &body,
        ))),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning: None,
    }
}
