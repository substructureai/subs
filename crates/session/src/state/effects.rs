use super::*;

impl SessionState {
    /// What open work names: a decision its trigger's call, a running script
    /// the calls it made.
    fn named(&self) -> std::collections::HashSet<(EffectKind, String)> {
        let running: std::collections::HashSet<&str> = self
            .effects_of(EffectKind::ToolCall)
            .filter(|e| e.tracking.is_unsettled())
            .map(|e| e.id.as_str())
            .collect();
        self.effects_of(EffectKind::Decision)
            .filter_map(|e| trigger_effect(&e.decision()?.trigger))
            .map(|(kind, id)| (kind, id.to_string()))
            .chain(
                self.effects_of(EffectKind::ToolCall)
                    .filter(|e| {
                        e.tool()
                            .and_then(|t| t.script.as_ref())
                            .is_some_and(|s| running.contains(s.parent.as_str()))
                    })
                    .map(|e| (EffectKind::ToolCall, e.id.clone())),
            )
            .collect()
    }

    /// An effect leaves when it is settled, its result is recorded if it is a
    /// tool call, and nothing open names it.
    pub(super) fn release(&mut self) {
        let named = self.named();
        let released: Vec<(EffectKind, String)> = self
            .effects
            .iter()
            .filter(|(key, e)| {
                !e.tracking.is_unsettled()
                    && !matches!(key.0, EffectKind::Decision | EffectKind::Subagent)
                    && !named.contains(*key)
                    && e.tool().is_none_or(|t| t.script.is_some() || t.recorded)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for (kind, id) in released {
            self.remove_effect(kind, &id);
            self.dequeue(kind, &id);
        }
        let ended: Vec<BranchId> = self
            .branches
            .iter()
            .filter(|(id, open)| !id.is_main() && open.run.is_none() && !self.names(id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ended {
            self.branches.remove(&id);
        }
    }

    pub(super) fn answered(&mut self, message: &Message, branch: &BranchId) {
        let Some(answer) = message.tool_call_id.as_deref() else {
            return;
        };
        for e in self.effects.values_mut().filter(|e| e.branch == *branch) {
            match &mut e.payload {
                EffectPayload::ToolCall(tool) if e.id == answer => tool.recorded = true,
                _ => {}
            }
        }
        self.release();
    }

    pub fn effect(&self, kind: EffectKind, id: &str) -> Option<&EffectState> {
        self.effects.get(&(kind, id.to_string()))
    }

    pub fn effect_mut(&mut self, kind: EffectKind, id: &str) -> Option<&mut EffectState> {
        self.effects.get_mut(&(kind, id.to_string()))
    }

    pub fn put_effect(&mut self, effect: EffectState) {
        self.effects
            .insert((effect.kind(), effect.id.clone()), effect);
    }

    pub fn has_effect(&self, kind: EffectKind, id: &str) -> bool {
        self.effects.contains_key(&(kind, id.to_string()))
    }

    pub fn tracking(&self, kind: EffectKind, id: &str) -> Option<&EffectTracking> {
        self.effect(kind, id).map(|e| &e.tracking)
    }

    pub fn effects_of(&self, kind: EffectKind) -> impl Iterator<Item = &EffectState> {
        self.effects.values().filter(move |e| e.kind() == kind)
    }

    pub fn llm_call(&self, id: &str) -> Option<&LlmCallState> {
        self.effect(EffectKind::LlmCall, id).and_then(|e| e.llm())
    }

    pub fn tool_result(&self, id: &str) -> Option<(String, bool)> {
        self.effect(EffectKind::ToolCall, id)?.tool_result()
    }

    pub fn tool_asked(&self, id: &str) -> Option<&ToolCallRequested> {
        self.effect(EffectKind::ToolCall, id)?.tool_asked()
    }

    pub fn tool_call(&self, id: &str) -> Option<&ToolCallState> {
        self.effect(EffectKind::ToolCall, id).and_then(|e| e.tool())
    }

    /// The calls a `run_code` call's script made, in order.
    pub fn script_calls(&self, parent: &str) -> Vec<&EffectState> {
        let mut calls: Vec<(u32, &EffectState)> = self
            .effects_of(EffectKind::ToolCall)
            .filter_map(|e| {
                let script = e.tool()?.script.as_ref()?;
                (script.parent == parent).then_some((script.seq, e))
            })
            .collect();
        calls.sort_by_key(|(seq, _)| *seq);
        calls.into_iter().map(|(_, e)| e).collect()
    }

    fn script_waits(&self, parent: &str) -> bool {
        !self.script_asked(parent).is_empty()
            || self
                .script_calls(parent)
                .iter()
                .any(|e| e.tracking.is_unsettled())
    }

    /// The calls a `run_code` call's script asked for that no decision has
    /// answered yet.
    pub fn script_asked(&self, parent: &str) -> &[ScriptAsk] {
        self.tool_call(parent)
            .map(|t| t.script_asked.as_slice())
            .unwrap_or_default()
    }

    /// The `run_code` call that asked for `id`, and the ask.
    pub fn script_ask(&self, id: &str) -> Option<(&str, &ScriptAsk)> {
        self.effects_of(EffectKind::ToolCall).find_map(|e| {
            let ask = e.tool()?.script_asked.iter().find(|a| a.id == id)?;
            Some((e.id.as_str(), ask))
        })
    }

    pub fn subagent(&self, id: &str) -> Option<&SubagentRequested> {
        self.effect(EffectKind::Subagent, id)
            .and_then(|e| e.subagent())
    }

    pub fn subagent_awaiting(&self, session_id: &str) -> Option<(&str, &SubagentRequested)> {
        self.effects_of(EffectKind::Subagent)
            .filter(|e| e.tracking.is_unsettled())
            .find_map(|e| {
                let sa = e.subagent()?;
                (sa.session_id == session_id).then_some((e.id.as_str(), sa))
            })
    }

    pub fn subagent_session(&self, session_id: &str) -> Option<&SubagentRequested> {
        self.effects_of(EffectKind::Subagent)
            .find_map(|e| e.subagent().filter(|sa| sa.session_id == session_id))
    }

    pub fn subagent_detached(&self, session_id: &str) -> Option<(&str, &SubagentRequested)> {
        let mut answered = None;
        for e in self.effects_of(EffectKind::Subagent) {
            let Some(sa) = e
                .subagent()
                .filter(|sa| sa.mode == SpawnMode::Detached && sa.session_id == session_id)
            else {
                continue;
            };
            match e.subagent_result() {
                None => return Some((e.id.as_str(), sa)),
                Some(_) => answered = answered.or(Some((e.id.as_str(), sa))),
            }
        }
        answered
    }

    pub fn connection(&self, path: &ConnectionPath) -> Option<&Connection> {
        self.connections.get(path)
    }

    pub fn worker_decision(&self, id: &str) -> Option<&WorkerDecisionState> {
        self.effect(EffectKind::Decision, id)
            .and_then(|e| e.decision())
    }

    pub fn dispatched_calls(&self) -> Vec<String> {
        self.effects
            .values()
            .filter_map(|e| match e.kind() {
                EffectKind::ToolCall | EffectKind::Subagent => Some(e.id.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn effects(&self) -> Vec<Effect> {
        let mut effects: Vec<Effect> = self
            .effects
            .values()
            .filter(|e| {
                matches!(
                    e.tracking.status(),
                    EffectStatus::Queued
                        | EffectStatus::Pending
                        | EffectStatus::Running
                        | EffectStatus::RetryScheduled
                )
            })
            .filter_map(|e| {
                let mut wire = Effect {
                    id: e.id.clone(),
                    kind: e.kind(),
                    status: e.tracking.status(),
                    attempt: e.tracking.retry.attempts,
                    deadline: e.tracking.deadline,
                    asked_at: e.asked_at.clone(),
                    name: None,
                    arguments: None,
                    handler: None,
                    stream: None,
                    agent_id: None,
                    session_id: None,
                    branch: e.branch.clone().into(),
                };
                match &e.payload {
                    EffectPayload::ToolCall(c) => {
                        let asked = e.tool_asked();
                        wire.name = asked.map(|a| a.name.clone());
                        wire.arguments = asked.map(|a| a.arguments.clone());
                        wire.handler = Some(c.handler.into());
                    }
                    EffectPayload::Subagent => {
                        wire.agent_id = e.subagent().map(|a| a.agent_id.clone());
                        wire.session_id = e.subagent().map(|a| a.session_id.clone());
                    }
                    EffectPayload::LlmCall(c) => {
                        wire.handler = Some(c.handler.into());
                        wire.stream = Some(c.stream);
                    }
                    EffectPayload::ConnectorSync => wire.name = Some(e.id.clone()),
                    EffectPayload::System1Call(c) => wire.name = Some(c.system1.clone()),
                    EffectPayload::Decision(_) | EffectPayload::Interrupt => return None,
                }
                Some(wire)
            })
            .collect();
        effects.sort_by(|a, b| a.id.cmp(&b.id));
        effects
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectTracking {
    pub(super) status: EffectStatus,
    pub retry: RetryState,
    pub retry_policy: RetryPolicy,
    pub deadline: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resend: bool,
}

impl EffectTracking {
    pub fn new(retry_policy: RetryPolicy, now: DateTime<Utc>) -> Self {
        let deadline = retry_policy.attempt_deadline(now);
        Self {
            status: EffectStatus::Pending,
            retry: RetryState::default(),
            retry_policy,
            deadline,
            started_at: Some(now),
            resend: false,
        }
    }

    pub fn new_queued(retry_policy: RetryPolicy) -> Self {
        Self {
            status: EffectStatus::Queued,
            retry: RetryState::default(),
            retry_policy,
            deadline: None,
            started_at: None,
            resend: false,
        }
    }

    pub fn status(&self) -> EffectStatus {
        self.status
    }

    fn move_to(&mut self, next: EffectStatus, from: &[EffectStatus]) {
        if !from.contains(&self.status) {
            tracing::error!(from = ?self.status, to = ?next, "illegal effect transition");
            #[cfg(test)]
            panic!("illegal effect transition {:?} → {next:?}", self.status);
        }
        self.status = next;
    }

    pub fn restart(&mut self, now: DateTime<Utc>) {
        self.move_to(
            EffectStatus::Pending,
            &[EffectStatus::Failed, EffectStatus::Completed],
        );
        self.retry = RetryState::default();
        self.deadline = self.retry_policy.attempt_deadline(now);
        self.started_at = Some(now);
    }

    pub fn requeue(&mut self) {
        self.move_to(
            EffectStatus::Queued,
            &[
                EffectStatus::Queued,
                EffectStatus::Pending,
                EffectStatus::Running,
                EffectStatus::RetryScheduled,
                EffectStatus::Failed,
            ],
        );
    }

    pub fn dispatch(&mut self, now: DateTime<Utc>) {
        self.move_to(
            EffectStatus::Pending,
            &[
                EffectStatus::Queued,
                EffectStatus::Pending,
                EffectStatus::RetryScheduled,
            ],
        );
        self.deadline = self.retry_policy.attempt_deadline(now);
        self.started_at.get_or_insert(now);
        self.retry.next_at = None;
        self.resend = false;
    }

    pub fn unsent(&mut self, retry_at: DateTime<Utc>) {
        self.move_to(EffectStatus::RetryScheduled, &[EffectStatus::Pending]);
        self.retry.next_at = Some(retry_at);
        self.retry.unsent = self.retry.unsent.saturating_add(1);
        self.deadline = None;
        self.resend = true;
    }

    pub fn run(&mut self) {
        self.move_to(EffectStatus::Running, &[EffectStatus::Pending]);
        self.deadline = None;
    }

    pub fn total_deadline(&self) -> Option<DateTime<Utc>> {
        self.started_at
            .and_then(|at| self.retry_policy.total_deadline(at))
    }

    pub fn expiry(&self) -> Option<DateTime<Utc>> {
        let total = self.total_deadline();
        match self.status {
            EffectStatus::Pending => match (self.deadline, total) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            EffectStatus::Running => total,
            _ => None,
        }
    }

    pub fn total_expired(&self, now: DateTime<Utc>) -> bool {
        self.total_deadline().is_some_and(|d| d <= now)
    }

    pub fn complete(&mut self) {
        self.move_to(
            EffectStatus::Completed,
            &[EffectStatus::Pending, EffectStatus::Running],
        );
    }

    pub fn void(&mut self) {
        self.move_to(
            EffectStatus::Failed,
            &[
                EffectStatus::Queued,
                EffectStatus::Pending,
                EffectStatus::Running,
                EffectStatus::RetryScheduled,
                EffectStatus::Failed,
            ],
        );
    }

    pub fn is_terminal_failure(&self, retryable: bool) -> bool {
        self.retry_policy.exhausted(&self.retry, retryable)
    }

    pub fn record_error(&mut self, retryable: bool, now: DateTime<Utc>) {
        let terminal = self.is_terminal_failure(retryable);
        self.retry = self.retry_policy.record_failure(&self.retry, now);
        let next = if terminal {
            self.retry.next_at = None;
            EffectStatus::Failed
        } else {
            EffectStatus::RetryScheduled
        };
        self.move_to(
            next,
            &[
                EffectStatus::Queued,
                EffectStatus::Pending,
                EffectStatus::RetryScheduled,
            ],
        );
    }

    pub fn is_ready(&self) -> bool {
        self.status == EffectStatus::Completed
    }

    pub fn is_in_flight(&self) -> bool {
        matches!(
            self.status,
            EffectStatus::Pending | EffectStatus::RetryScheduled
        )
    }

    pub fn is_queued(&self) -> bool {
        self.status == EffectStatus::Queued
    }

    pub fn is_open(&self) -> bool {
        self.is_queued() || self.is_in_flight()
    }

    pub fn is_unsettled(&self) -> bool {
        self.is_open() || self.status == EffectStatus::Running
    }

    pub fn earliest_wake(&self) -> Option<DateTime<Utc>> {
        match self.status {
            EffectStatus::Pending | EffectStatus::Running => self.expiry(),
            EffectStatus::RetryScheduled => self.retry.next_at,
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectState {
    pub id: String,
    pub tracking: EffectTracking,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_at: Option<String>,
    #[serde(default, skip_serializing_if = "BranchId::is_main")]
    pub branch: BranchId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// The node that asked it, once it is in the tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<crate::tree::NodeRef>,
    /// The node that answered it, once answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<crate::tree::NodeRef>,
    pub payload: EffectPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EffectPayload {
    LlmCall(LlmCallState),
    ToolCall(ToolCallState),
    Subagent,
    ConnectorSync,
    Decision(WorkerDecisionState),
    System1Call(System1CallState),
    /// A person is asked. The effect's `asked_at` is the node it pauses;
    /// without one, every branch pauses.
    Interrupt,
}

impl EffectState {
    pub fn question_id(&self) -> Option<&str> {
        self.question.as_deref().map(|q| q.id())
    }

    /// The event that asked it.
    pub fn asked(&self) -> Option<&EventPayload> {
        match &self.question.as_deref()?.fact {
            crate::tree::Fact::Ask { by, .. } => Some(by),
            _ => None,
        }
    }

    /// The event that answered it.
    pub fn answered(&self) -> Option<&EventPayload> {
        match &self.answer.as_deref()?.fact {
            crate::tree::Fact::Answer { by, .. } => Some(by),
            _ => None,
        }
    }

    pub fn interrupt_asked(&self) -> Option<&SessionInterrupted> {
        match self.asked()? {
            EventPayload::SessionInterrupted(p) => Some(p),
            _ => None,
        }
    }

    pub fn subagent(&self) -> Option<&SubagentRequested> {
        match self.asked()? {
            EventPayload::SubagentRequested(p) => Some(p),
            _ => None,
        }
    }

    /// A subagent's result and whether it is an error, once it has one.
    pub fn subagent_result(&self) -> Option<(String, bool)> {
        match self.answered()? {
            EventPayload::SubagentTurnCompleted(p) => Some(match &p.error {
                Some(error) => (error.message.clone(), true),
                None => (super::json_to_string(&p.data), false),
            }),
            EventPayload::SubagentErrored(p) => Some((p.error.message.clone(), true)),
            _ => None,
        }
    }

    pub fn tool_asked(&self) -> Option<&ToolCallRequested> {
        match self.asked()? {
            EventPayload::ToolCallRequested(p) => Some(p),
            _ => None,
        }
    }

    /// A tool's result and whether it is an error, once it has one.
    pub fn tool_result(&self) -> Option<(String, bool)> {
        match self.answered()? {
            EventPayload::ToolCallCompleted(p) => Some((p.result.rendered(), false)),
            EventPayload::ToolCallErrored(p) => Some((p.error.message.clone(), true)),
            _ => None,
        }
    }
}

impl EffectPayload {
    pub fn kind(&self) -> EffectKind {
        match self {
            EffectPayload::LlmCall(_) => EffectKind::LlmCall,
            EffectPayload::ToolCall(_) => EffectKind::ToolCall,
            EffectPayload::Subagent => EffectKind::Subagent,
            EffectPayload::ConnectorSync => EffectKind::ConnectorSync,
            EffectPayload::Decision(_) => EffectKind::Decision,
            EffectPayload::System1Call(_) => EffectKind::System1Call,
            EffectPayload::Interrupt => EffectKind::Interrupt,
        }
    }
}

macro_rules! payload_views {
    ($($get:ident, $get_mut:ident => $variant:ident($ty:ty)),* $(,)?) => {
        impl EffectState {
            pub fn kind(&self) -> EffectKind {
                self.payload.kind()
            }

            $(
                pub fn $get(&self) -> Option<&$ty> {
                    match &self.payload {
                        EffectPayload::$variant(v) => Some(v),
                        _ => None,
                    }
                }
                pub fn $get_mut(&mut self) -> Option<&mut $ty> {
                    match &mut self.payload {
                        EffectPayload::$variant(v) => Some(v),
                        _ => None,
                    }
                }
            )*
        }
    };
}

payload_views! {
    llm, llm_mut => LlmCall(LlmCallState),
    tool, tool_mut => ToolCall(ToolCallState),
    decision, decision_mut => Decision(WorkerDecisionState),
    system1, system1_mut => System1Call(System1CallState),
}

impl EffectState {
    pub fn new(id: impl Into<String>, tracking: EffectTracking, payload: EffectPayload) -> Self {
        Self {
            id: id.into(),
            tracking,
            asked_at: None,
            branch: BranchId::MAIN,
            turn: None,
            question: None,
            answer: None,
            payload,
        }
    }

    pub fn at(mut self, anchor: Option<&str>) -> Self {
        self.asked_at = anchor.map(str::to_string);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmCallState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_seq: Option<u64>,
    pub llm: String,
    pub spec: LlmCallSpec,
    pub stream: bool,
    pub handler: LlmHandler,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<LlmFormat>,
    pub defer_tools_strategy: DeferToolsStrategy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmCallSpec {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<LlmTool>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::json::option_f64"
    )]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningConfig>,
}

impl LlmCallSpec {
    pub fn to_request(&self, messages: Vec<Message>) -> LlmRequest {
        self.to_wire_request(messages.into_iter().map(DraftMessage::from).collect())
    }

    pub fn to_wire_request(&self, messages: Vec<DraftMessage>) -> LlmRequest {
        LlmRequest {
            model: self.model.clone(),
            messages,
            tools: self.tools.clone(),
            temperature: self.temperature,
            max_completion_tokens: self.max_completion_tokens,
            reasoning: self.reasoning.clone(),
        }
    }
}

impl From<&LlmRequest> for LlmCallSpec {
    fn from(r: &LlmRequest) -> Self {
        Self {
            model: r.model.clone(),
            tools: r.tools.clone(),
            temperature: r.temperature,
            max_completion_tokens: r.max_completion_tokens,
            reasoning: r.reasoning.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallState {
    pub handler: ToolHandler,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ConnectorTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<ScriptCaller>,
    /// For `run_code`: CPU its script's runs have used.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub script_cpu_ms: u64,
    /// For `run_code`: bytes of files its script's runs have read.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub script_file_bytes: u64,
    /// For `run_code`: the skills' files, as its script's first step stored
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_skill_files: Option<Vec<crate::codemode::StoredFile>>,
    /// For `run_code`: calls its script asked for that no decision has
    /// started or refused yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_asked: Vec<ScriptAsk>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recorded: bool,
}

impl ToolCallState {
    /// For `run_code`: the language its script is in.
    pub fn script_language(&self) -> Option<crate::codemode::Language> {
        match self.target {
            Some(ConnectorTarget::Code { language }) => Some(language),
            _ => None,
        }
    }
}

pub(crate) fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct System1CallState {
    pub system1: String,
    pub request: System1Request,
}

/// What a connection answered when it was last synced.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Connection {
    pub status: Synced,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<RemoteTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthNeed>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Synced {
    #[default]
    Asked,
    Ready,
    Failed,
}

pub(super) fn trigger_effect(trigger: &Trigger) -> Option<(EffectKind, &str)> {
    match trigger {
        Trigger::ToolFinished { id, .. }
        | Trigger::ToolExecute { id, .. }
        | Trigger::CodemodeCalls { id, .. } => Some((EffectKind::ToolCall, id)),
        Trigger::SubagentFinished { id, .. } => Some((EffectKind::Subagent, id)),
        Trigger::LlmFinished { id, .. } | Trigger::LlmExecute { id, .. } => {
            Some((EffectKind::LlmCall, id))
        }
        Trigger::System1Finished { id, .. } => Some((EffectKind::System1Call, id)),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerDecisionState {
    pub trigger: Trigger,
    #[serde(default, skip_serializing_if = "BranchId::is_main")]
    pub branch: BranchId,
    pub source_event_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<Box<DecisionTurn>>,
}

impl WorkerDecisionState {
    pub fn built_at(&self) -> u64 {
        self.dispatched_seq.unwrap_or(self.source_event_sequence)
    }
}

impl View {
    /// Whether a `run_code` call's script can take its next step: none of
    /// its calls is open, and no interrupt holds it.
    pub fn script_runs(&self, parent: &str) -> bool {
        let anchor = self
            .effect(EffectKind::ToolCall, parent)
            .and_then(|e| e.asked_at.as_deref());
        !self.script_waits(parent) && !self.anchor_parked(anchor)
    }
}

#[cfg(test)]
mod effect_tests {
    use super::*;

    #[test]
    fn effect_serializes_flat_tagged_and_round_trips() {
        let e = Effect {
            id: "call_1".to_string(),
            kind: EffectKind::ToolCall,
            status: EffectStatus::Pending,
            attempt: 0,
            deadline: None,
            asked_at: Some("n1".to_string()),
            name: Some("get_weather".to_string()),
            arguments: Some("{}".to_string()),
            handler: Some(crate::protocol::Handler::Worker),
            stream: None,
            agent_id: None,
            session_id: None,
            branch: None,
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["id"], "call_1");
        assert_eq!(json["status"], "pending");
        assert_eq!(json["kind"], "tool_call");
        assert_eq!(json["name"], "get_weather");
        assert_eq!(json["handler"], "worker");
        assert!(json.get("stream").is_none());
        assert!(json.get("agent_id").is_none());
        let back: Effect = serde_json::from_value(json).unwrap();
        assert_eq!(back, e);
    }
}
