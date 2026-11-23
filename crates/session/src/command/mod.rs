use std::collections::BTreeMap;

use crate::state::View;
use chrono::{DateTime, Utc};

use super::decision::{Action, LlmHandler, Trigger};
use super::effects::{self, decision_queued, void_events, Settle};
use super::events::*;
use super::schedule::{self, ScheduleStep};
use super::state::{EffectTracking, EventMeta, SessionState, WorkKind};
use crate::cx::Cx;
use crate::ids::Ids;
use crate::protocol::{
    AgentConfig, BranchMode, ClientMessage, ClientPayload, DraftMessage, EffectStatus,
    InterruptOrigin, LlmFormat, LlmRequest, QueueMode, RetryOverride, RetryPolicy, SessionOwner,
    WorkerRef, WorkerState,
};
use crate::protocol::{ErrorInfo, HeldCall};
use crate::retry::RetryTarget;
use crate::state::BranchId;
use crate::system1::System1Request;
use crate::Caller;

pub use super::effects::{Outcome, SettleError};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, strum::IntoStaticStr)]
#[serde(tag = "command", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum CommandPayload {
    CreateSession {
        agent_id: String,
        owner: SessionOwner,
        worker_retry: RetryPolicy,
        agent: Option<Box<AgentConfig>>,
        state: Option<WorkerState>,
        worker: Option<WorkerRef>,
        #[serde(default)]
        events: Option<String>,
    },
    SubmitClientPayload {
        payload: ClientPayload,
        turn: TurnTarget,
        #[serde(default)]
        queue: QueueMode,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        metadata: BTreeMap<String, String>,
    },
    SendMessage {
        message: DraftMessage,
        #[allow(dead_code)]
        stream: bool,
        turn_id: Option<String>,
        parent_id: Option<String>,
    },
    RequestLlmCall {
        call_id: String,
        llm: String,
        request: LlmRequest,
        stream: bool,
        retry: RetryPolicy,
        handler: LlmHandler,
        format: Option<LlmFormat>,
    },
    SettleEffect {
        kind: WorkKind,
        id: String,
        attempt: Option<u32>,
        outcome: Outcome,
    },
    RequestSystem1Call {
        call_id: String,
        system1: String,
        request: System1Request,
        retry: RetryPolicy,
    },
    RequestToolCall {
        tool_call_id: String,
        name: String,
        arguments: String,
        retry: Option<RetryOverride>,
    },
    RequestSubagent {
        session_id: Option<String>,
        agent_id: String,
        tool_call_id: String,
        message: Option<DraftMessage>,
        retry: RetryPolicy,
        decision_id: String,
        mode: Option<BranchMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<Box<AgentConfig>>,
    },
    Interrupt {
        interrupt_id: String,
        reason: String,
        payload: serde_json::Value,
    },
    ResumeInterrupt {
        interrupt_id: String,
        payload: serde_json::Value,
    },
    SubmitWorkerDecision {
        decision_id: String,
        transcript: Vec<DraftMessage>,
        actions: Vec<Action>,
        state: Option<WorkerState>,
        agent: Option<AgentConfig>,
    },
    CancelSession {
        /// Drop the messages that wait for the turn, instead of running them
        /// next.
        #[serde(default)]
        drop_queued: bool,
    },
    FinishTurn {
        data: serde_json::Value,
    },
    CompleteTurn,
    Wake {
        now: DateTime<Utc>,
    },
    DeliveryFailed(crate::delivery::Undelivered),
    WorkUnsent {
        unsent: Vec<crate::delivery::Unsent>,
    },
    DeliveryRecovered {
        subscription: String,
        through: u64,
    },
    ResumeDelivery {
        subscription: String,
    },
}

impl CommandPayload {
    pub fn kind(&self) -> &'static str {
        self.into()
    }

    pub fn natural_id(&self) -> Option<crate::entry::CommandId> {
        match self {
            Self::SettleEffect {
                kind,
                id,
                attempt,
                outcome,
            } => match outcome {
                Outcome::Script { .. } => None,
                _ => Some(crate::work::WorkId::new(*kind, id.clone(), *attempt).settle_id()),
            },
            _ => None,
        }
    }

    pub fn settle(
        kind: WorkKind,
        id: impl Into<String>,
        attempt: Option<u32>,
        outcome: impl Into<Outcome>,
    ) -> Self {
        CommandPayload::SettleEffect {
            kind,
            id: id.into(),
            attempt,
            outcome: outcome.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "turn_id", rename_all = "snake_case")]
pub enum TurnTarget {
    Open(String),
    Continue(String),
    Detached,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error, serde::Serialize, serde::Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum SessionError {
    #[error("session has not been created")]
    SessionNotCreated,
    #[error("session already exists")]
    SessionAlreadyCreated,
    #[error("session is interrupted")]
    SessionInterrupted,
    #[error("session start failed")]
    SessionStartFailed,
    #[error("turn already active: {turn_id}")]
    TurnAlreadyActive { turn_id: String },
    #[error("turn already completed: {turn_id}")]
    TurnAlreadyCompleted { turn_id: String },
    #[error("session has no active turn")]
    NoActiveTurn,
    #[error("client subject is required")]
    MissingSubject,
    #[error("session access denied")]
    SessionAccessDenied,
    #[error("effect not found")]
    EffectNotFound,
    #[error("effect is not pending")]
    EffectNotPending,
    #[error("effect attempt mismatch")]
    EffectAttemptMismatch,
    #[error("caller may not settle this effect")]
    EffectWrongHandler,
}

impl Action {
    fn into_command(self, decision_id: &str) -> Option<CommandPayload> {
        match self {
            Action::CallLlm {
                id,
                llm,
                request,
                stream,
                retry,
                handler,
                format,
                branch: _,
            } => Some(CommandPayload::RequestLlmCall {
                call_id: id,
                llm,
                request,
                stream,
                retry,
                handler,
                format,
            }),
            Action::CallSystem1 {
                id,
                system1,
                request,
                retry,
            } => Some(CommandPayload::RequestSystem1Call {
                call_id: id,
                system1,
                request,
                retry,
            }),
            Action::CallTool {
                id,
                name,
                arguments,
                retry,
            } => Some(CommandPayload::RequestToolCall {
                tool_call_id: id,
                name,
                arguments,
                retry,
            }),
            Action::SpawnSubagent {
                session_id,
                agent_id,
                tool_call_id,
                message,
                retry,
                mode,
                config,
            } => Some(CommandPayload::RequestSubagent {
                session_id,
                agent_id,
                tool_call_id,
                message,
                retry,
                decision_id: decision_id.to_string(),
                mode,
                config,
            }),
            Action::ToolResult {
                id,
                attempt,
                result,
            } => Some(CommandPayload::settle(
                WorkKind::ToolCall,
                id,
                attempt,
                Outcome::Tool { result },
            )),
            Action::LlmResult {
                id,
                attempt,
                response,
            } => Some(CommandPayload::settle(
                WorkKind::LlmCall,
                id,
                attempt,
                Outcome::Llm(Box::new(response)),
            )),
            Action::ToolError {
                id,
                attempt,
                error,
                retryable,
                ..
            } => Some(CommandPayload::settle(
                WorkKind::ToolCall,
                id,
                attempt,
                Outcome::from(SettleError::new(error, retryable)),
            )),
            Action::LlmError {
                id,
                attempt,
                error,
                retryable,
            } => Some(CommandPayload::settle(
                WorkKind::LlmCall,
                id,
                attempt,
                Outcome::from(SettleError::new(error, retryable)),
            )),
            Action::CloseBranch { .. }
            | Action::PromoteBranch { .. }
            | Action::Interrupt { .. }
            | Action::ResolveInterrupt { .. }
            | Action::SyncConnector { .. }
            | Action::Done { .. }
            | Action::Fail { .. }
            | Action::ReplaceContext { .. } => None,
        }
    }
}

struct Completion {
    index: usize,
    tool_call_id: String,
    name: String,
    result: String,
}

impl SessionState {
    pub fn void_effects(
        &self,
        stranded: impl Fn(WorkKind, &EffectTracking, Option<&str>) -> bool,
    ) -> Vec<EventPayload> {
        self.void_effects_where(|e| {
            e.branch.is_main() && stranded(e.kind(), &e.tracking, e.asked_at.as_deref())
        })
    }

    pub fn void_effects_where(
        &self,
        stranded: impl Fn(&super::state::EffectState) -> bool,
    ) -> Vec<EventPayload> {
        self.effects
            .values()
            .filter(|e| {
                matches!(
                    e.kind(),
                    WorkKind::ToolCall
                        | WorkKind::LlmCall
                        | WorkKind::Subagent
                        | WorkKind::System1Call
                )
            })
            .filter(|e| stranded(e))
            .map(|e| {
                EventPayload::CallVoided(CallVoided {
                    kind: e.kind(),
                    id: e.id.clone(),
                    node: None,
                    reason: Default::default(),
                })
            })
            .collect()
    }

    fn finish_turn_events(
        &self,
        ids: &Ids,
        data: serde_json::Value,
        caller: &Caller,
    ) -> Result<Vec<EventPayload>, SessionError> {
        SessionState::ensure_internal(caller)?;
        Ok(self.turn_finished_events(ids, data))
    }

    fn turn_finished_events(&self, ids: &Ids, data: serde_json::Value) -> Vec<EventPayload> {
        match self.turn.as_ref().filter(|t| t.ending.is_none()) {
            Some(turn) => vec![decision_queued(
                ids,
                Trigger::turn_finished(turn.id.clone(), data, turn.cost, turn.usage.clone()),
            )],
            None => vec![EventPayload::SessionDone(SessionDone {})],
        }
    }
}

pub struct Working {
    view: View,
    ids: Ids,
    seq: u64,
    now: DateTime<Utc>,
    plan_now: DateTime<Utc>,
    events: Vec<(EventPayload, EventMeta)>,
    waiting: Option<String>,
    joining: Option<String>,
    scope: BranchId,
}

impl std::ops::Deref for Working {
    type Target = View;
    fn deref(&self) -> &View {
        &self.view
    }
}

impl Working {
    pub fn new(state: View, seq: u64, now: DateTime<Utc>) -> Self {
        let ids = Ids::new(&state.session_id, seq, now);
        Self {
            view: state,
            ids,
            seq,
            now,
            plan_now: now,
            events: Vec::new(),
            waiting: None,
            joining: None,
            scope: BranchId::MAIN,
        }
    }

    fn emit(&mut self, mut payload: EventPayload) {
        self.stamp(&mut payload);
        self.place(&mut payload);
        self.stamp_turn(&mut payload);
        #[cfg(test)]
        assert!(
            matches!(payload, EventPayload::NewMessage(_))
                || crate::tree::Node::of_event(&payload).is_none()
                || crate::tree::place_mut(&mut payload.clone()).is_some(),
            "a node this event writes is not stamped: {payload:?}"
        );
        self.seq += 1;
        self.view.apply(
            &payload,
            &super::state::ApplyContext {
                occurred_at: self.now,
                sequence: self.seq,
            },
        );
        let meta = self.view.event_meta(self.now);
        self.events.push((payload, meta));
        #[cfg(test)]
        self.check_invariants();
    }

    /// Stamps a node with the turn its branch is running for, and a copy
    /// with its original's.
    fn stamp_turn(&self, payload: &mut EventPayload) {
        let turn = |branch: Option<&str>| match branch {
            None => self.turn.as_ref().map(|t| t.id.clone()),
            Some(b) => self
                .open_run(&BranchId::from(b))
                .and_then(|r| r.turn_id.clone()),
        };
        if let EventPayload::NewMessage(m) = payload {
            if m.turn.is_none() {
                m.turn = match &m.copied_from {
                    Some(original) => self.tree.get(original).and_then(|n| n.place.turn.clone()),
                    None => turn(m.branch.as_deref()),
                };
            }
        } else if let Some(place) = crate::tree::place_mut(payload) {
            if place.turn.is_none() {
                place.turn = turn(place.branch.as_deref());
            }
        }
    }

    /// Puts a question or an answer in the tree: a question at its branch's
    /// pointer unless its live work is already asked on that path, an answer
    /// there while its question is on that path and aside below it when not.
    fn place(&self, payload: &mut EventPayload) {
        use WorkKind as K;
        match payload {
            EventPayload::LlmCallRequested(p) => {
                let branch = p.branch.clone().into();
                p.node = match p.attempt {
                    0 => Some(self.pointer_place(&branch, false)),
                    _ => self.ask_place(K::LlmCall, &p.id, &branch, false),
                }
            }
            EventPayload::ToolCallRequested(p) => {
                p.node = self.ask_place(K::ToolCall, &p.id, &p.branch.clone().into(), false)
            }
            EventPayload::SubagentRequested(p) => {
                p.node = self.ask_place(K::Subagent, &p.id, &p.branch.clone().into(), false)
            }
            EventPayload::SessionInterrupted(p) => {
                let branch = p.branch.clone().into();
                p.node = self.ask_place(K::Interrupt, &p.interrupt_id, &branch, false)
            }
            EventPayload::ConnectorSyncRequested(p) => {
                p.node =
                    self.ask_place(K::ConnectorSync, &p.path.to_string(), &BranchId::MAIN, true)
            }
            EventPayload::System1CallRequested(p) => {
                p.node = self.ask_place(K::System1Call, &p.id, &p.branch.clone().into(), false)
            }
            EventPayload::DecisionDispatched(p) => {
                let branch = self.effect(K::Decision, &p.id).map(|e| e.branch.clone());
                p.node = branch.and_then(|b| self.ask_place(K::Decision, &p.id, &b, false))
            }
            EventPayload::ToolCallCompleted(p) => p.node = self.answer_place(K::ToolCall, &p.id),
            EventPayload::LlmCallCompleted(p) => p.node = self.answer_place(K::LlmCall, &p.id),
            EventPayload::InterruptResumed(p) => {
                p.node = self.answer_place(K::Interrupt, &p.interrupt_id)
            }
            EventPayload::ConnectorSyncCompleted(p) => {
                p.node = self.answer_place(K::ConnectorSync, &p.path.to_string())
            }
            EventPayload::System1CallCompleted(p) => {
                p.node = self.answer_place(K::System1Call, &p.id)
            }
            EventPayload::DecisionCompleted(p) => p.node = self.answer_place(K::Decision, &p.id),
            EventPayload::SubagentStarted(p) => {
                let detached = self
                    .subagent(&p.id)
                    .is_some_and(|sa| sa.mode == BranchMode::Detached);
                if detached {
                    p.node = self.answer_place(K::Subagent, &p.id);
                }
            }
            EventPayload::SubagentTurnCompleted(p) => {
                p.node = self
                    .answer_place(K::Subagent, &p.id)
                    .or_else(|| self.result_place(&p.id))
            }
            EventPayload::ToolCallErrored(p) if self.terminal(K::ToolCall, &p.id, p.retryable) => {
                p.node = self.answer_place(K::ToolCall, &p.id)
            }
            EventPayload::LlmCallErrored(p) if self.terminal(K::LlmCall, &p.id, p.retryable) => {
                p.node = self.answer_place(K::LlmCall, &p.id)
            }
            EventPayload::SubagentErrored(p) if self.terminal(K::Subagent, &p.id, p.retryable) => {
                p.node = self.answer_place(K::Subagent, &p.id)
            }
            EventPayload::System1CallErrored(p)
                if self.terminal(K::System1Call, &p.id, p.retryable) =>
            {
                p.node = self.answer_place(K::System1Call, &p.id)
            }
            EventPayload::ConnectorSyncErrored(p)
                if self.terminal(K::ConnectorSync, &p.path.to_string(), p.retryable) =>
            {
                p.node = self.answer_place(K::ConnectorSync, &p.path.to_string())
            }
            EventPayload::DecisionErrored(p) if self.terminal(K::Decision, &p.id, p.retryable) => {
                p.node = self.answer_place(K::Decision, &p.id)
            }
            EventPayload::CallVoided(p) => p.node = self.answer_place(p.kind, &p.id),
            EventPayload::DecisionDropped(p) => p.node = self.answer_place(K::Decision, &p.id),
            _ => {}
        }
    }

    fn ask_place(
        &self,
        kind: WorkKind,
        id: &str,
        branch: &BranchId,
        aside: bool,
    ) -> Option<crate::tree::Place> {
        let leaf = self.pointer(branch);
        let asked = self.effect(kind, id).and_then(|e| e.question_id());
        let live = self
            .effect(kind, id)
            .is_some_and(|e| e.tracking.is_unsettled());
        if let Some(question) = asked.filter(|_| live) {
            if aside || self.tree.up(leaf.as_deref()).any(|n| n.id() == question) {
                return None;
            }
        }
        Some(self.pointer_place(branch, aside))
    }

    /// A new node at `branch`'s pointer.
    fn pointer_place(&self, branch: &BranchId, aside: bool) -> crate::tree::Place {
        crate::tree::Place {
            id: self.ids.next(),
            parent_id: self.pointer(branch),
            branch: branch.clone().into(),
            aside,
            turn: None,
        }
    }

    fn terminal(&self, kind: WorkKind, id: &str, retryable: bool) -> bool {
        self.effect(kind, id)
            .is_some_and(|e| e.tracking.is_terminal_failure(retryable))
    }

    fn answer_place(&self, kind: WorkKind, id: &str) -> Option<crate::tree::Place> {
        let effect = self
            .effect(kind, id)
            .filter(|e| e.tracking.is_unsettled())?;
        let question = effect.question_id()?.to_string();
        let leaf = self.pointer(&effect.branch);
        let on_path = self.tree.up(leaf.as_deref()).any(|n| n.id() == question);
        Some(crate::tree::Place {
            id: self.ids.next(),
            parent_id: match on_path {
                true => leaf,
                false => Some(question),
            },
            branch: effect.branch.clone().into(),
            aside: !on_path,
            turn: None,
        })
    }

    /// A detached run's result, after its call settled: aside below the
    /// question.
    fn result_place(&self, id: &str) -> Option<crate::tree::Place> {
        let question = self.question(WorkKind::Subagent, id)?;
        let Some(EventPayload::SubagentRequested(asked)) = question.fact.by() else {
            return None;
        };
        if asked.mode != BranchMode::Detached {
            return None;
        }
        Some(crate::tree::Place {
            id: self.ids.next(),
            parent_id: Some(question.id().to_string()),
            branch: question.place.branch.clone(),
            aside: true,
            turn: None,
        })
    }

    #[cfg(test)]
    fn check_invariants(&self) {
        if let Err(violation) = self.view.check_invariants() {
            panic!("{violation}; events: {:?}", self.events);
        }
        for node in self.tree.unwritten() {
            let parent = node.parent().and_then(|p| self.tree.get(p));
            assert!(
                node.place.aside || !parent.is_some_and(|p| p.place.aside),
                "{} hangs below an aside node",
                node.id()
            );
            let Some((work, call)) = node.fact.answer() else {
                continue;
            };
            assert!(
                self.tree
                    .up(node.parent())
                    .any(|n| n.fact.question() == Some((work, call))),
                "the answer to {call} sits below no question for it"
            );
        }
    }

    fn emit_all(&mut self, mut events: Vec<EventPayload>) {
        for event in &mut events {
            self.stamp(event);
        }
        for event in events {
            self.emit(event);
        }
    }

    /// Gives a queued decision the branch and anchor of the work its trigger
    /// names, read before the batch settles that work.
    fn stamp(&self, payload: &mut EventPayload) {
        let EventPayload::DecisionQueued(p) = payload else {
            return;
        };
        let asked = crate::state::trigger_effect(&p.trigger)
            .filter(|(kind, id)| self.effect(*kind, id).is_none())
            .and_then(|(kind, id)| self.question(kind, id));
        if p.branch.is_none() {
            p.branch = match &asked {
                Some(node) => node.branch().map(str::to_string),
                None => self
                    .trigger_branch(&p.trigger)
                    .and_then(|b| b.name().map(str::to_string)),
            };
        }
        if p.anchor.is_none() {
            p.anchor = match &asked {
                Some(node) => node.parent().map(str::to_string),
                None => self.trigger_anchor(&p.trigger).map(str::to_string),
            };
        }
    }

    fn cx(&self) -> Cx<'_> {
        Cx::new(&self.view, &self.ids).scoped(&self.scope)
    }

    fn then(&mut self, step: impl FnOnce(&Cx<'_>) -> Vec<EventPayload>) -> &mut Self {
        let events = step(&self.cx());
        self.emit_all(events);
        self
    }

    fn try_then(
        &mut self,
        step: impl FnOnce(&Cx<'_>) -> Result<Vec<EventPayload>, SessionError>,
    ) -> Result<&mut Self, SessionError> {
        let events = step(&self.cx())?;
        self.emit_all(events);
        Ok(self)
    }

    pub fn checked(&self) -> Result<(), crate::store::StoreError> {
        self.view.tree.poisoned().map_or(Ok(()), Err)
    }

    pub fn waiting_turn(&self) -> Option<&str> {
        self.waiting.as_deref()
    }

    /// The turn a joining message opens when the running turn ends first.
    pub fn joining_turn(&self) -> Option<&str> {
        let waiting = self.waiting_join()?;
        self.joining
            .as_deref()
            .filter(|t| *t == waiting.turn_id && self.active_turn_id().is_some())
    }

    pub fn finish(self) -> (View, Vec<(EventPayload, EventMeta)>) {
        #[cfg(test)]
        self.check_open_work();
        (self.view, self.events)
    }

    #[cfg(test)]
    fn check_open_work(&self) {
        for ((work, call), e) in &self.state.effects {
            assert!(
                *work == WorkKind::Decision || e.tracking.is_unsettled(),
                "{work:?} {call} is settled but still in the table"
            );
        }
        let mut branches: std::collections::BTreeSet<BranchId> =
            self.state.branches.keys().cloned().collect();
        branches.insert(BranchId::MAIN);
        branches.extend(self.state.effects.values().map(|e| e.branch.clone()));
        for branch in branches {
            let path = self
                .pointer(&branch)
                .map(|l| self.path_ids(&l))
                .unwrap_or_default();
            let mut owed = Vec::new();
            for ((work, call), e) in &self.state.effects {
                let Some(question) = e.question_id().map(str::to_string) else {
                    continue;
                };
                if self.tree.get(&question).is_some_and(|q| q.place.aside) {
                    continue;
                }
                if e.branch != branch || !e.tracking.is_unsettled() {
                    continue;
                }
                if !path.contains(&question) {
                    let waiting = *work == WorkKind::Decision
                        && matches!(
                            e.tracking.status(),
                            EffectStatus::Queued | EffectStatus::RetryScheduled
                        );
                    assert!(
                        waiting || *work == WorkKind::Interrupt,
                        "{work:?} {call} ({:?}) was left behind by {branch:?} but not voided; events: {:?}",
                        e.tracking.status(),
                        self.events.iter().map(|(e, _)| format!("{e:?}").chars().take(200).collect::<String>()).collect::<Vec<_>>()
                    );
                    continue;
                }
                owed.push(crate::state::Asked {
                    work: *work,
                    call: call.clone(),
                    question,
                });
            }
            for asked in &owed {
                let effect = &self.state.effects[&(asked.work, asked.call.clone())];
                assert!(
                    effect.answer.is_none(),
                    "{:?} {} is owed but holds an answer",
                    asked.work,
                    asked.call
                );
                let node = self.tree.get(&asked.question).expect("its question");
                if let crate::tree::Fact::Ask { by, .. } = &node.fact {
                    assert!(
                        asked_as(&effect.payload, by),
                        "{:?} {} is not what its question asked",
                        asked.work,
                        asked.call
                    );
                }
            }
            let mut open = self.open(&branch);
            owed.sort();
            open.sort();
            assert_eq!(
                open, owed,
                "{branch:?}: the open questions on its path are not its unsettled work; events: {:?}",
                self.events
            );
        }
    }

    fn schedule(&mut self) {
        let mut swept = false;
        loop {
            let Some(step) = schedule::plan(&self.view, self.plan_now)
                .into_iter()
                .find(|step| !(swept && step.is_sweep()))
            else {
                return;
            };
            swept |= step.is_sweep();
            self.execute(step);
        }
    }

    fn execute(&mut self, step: ScheduleStep) {
        match step {
            ScheduleStep::RequestFetch { connection_id } => {
                let config = self.view.on(&BranchId::MAIN).retry_config();
                self.emit(EventPayload::ConnectorSyncRequested(
                    ConnectorSyncRequested {
                        node: None,
                        path: connection_id,
                        attempt: 0,
                        retry: RetryPolicy::resolve(
                            None,
                            config.as_ref(),
                            RetryTarget::ConnectorSync,
                        ),
                    },
                ));
            }
            ScheduleStep::Dispatch { kind, id } => self.dispatch(kind, id),
            ScheduleStep::VoidPhantom { kind, id } => {
                self.then(|_| void_events(kind, id));
            }
            ScheduleStep::TimeOut { kind, id } => self.time_out(kind, id),
            ScheduleStep::Retry { kind, id } => {
                self.then(|s| kind.spec().retry(s, &id));
            }
            ScheduleStep::Resend { kind, id } => {
                self.then(|s| kind.spec().resend(s, &id));
            }
            ScheduleStep::EndQuietTurn => {
                self.then(|s| s.turn_finished_events(s.ids(), serde_json::Value::Null));
            }
            ScheduleStep::RedispatchDecision { decision_id } => {
                self.then(|s| WorkKind::Decision.spec().resend(s, &decision_id));
            }
        }
    }

    fn dispatch(&mut self, kind: WorkKind, id: String) {
        let spec = kind.spec();
        let on_branch = self
            .subagent(&id)
            .filter(|_| kind == WorkKind::Subagent)
            .and_then(|sa| sa.on_branch.as_ref())
            .is_some_and(|on| !on.resolves());
        self.then(|s| spec.dispatch(s, &id));
        if on_branch {
            self.start_subagent_branch(&id, None);
            return;
        }
        if let Some(trigger) = spec.execute_trigger(&self.state, &id) {
            let queued = decision_queued(&self.ids, trigger);
            self.emit(queued);
        }
        if kind == WorkKind::ToolCall {
            self.answer_locally(&id);
        }
    }

    fn answer_locally(&mut self, id: &str) {
        let Some(result) = self.view.local_connector_answer(id) else {
            return;
        };
        let outcome = match result.is_error {
            true => Outcome::Error(SettleError::new(
                ErrorInfo::new(crate::protocol::ErrorCode::HandlerError, result.rendered()),
                false,
            )),
            false => Outcome::Tool { result },
        };
        let spec = WorkKind::ToolCall.spec();
        self.then(|s| spec.settle(s, id, outcome));
    }

    fn time_out(&mut self, kind: WorkKind, id: String) {
        let spec = kind.spec();
        let now = self.plan_now;
        self.then(|s| {
            let total = s.tracking(kind, &id).is_some_and(|t| t.total_expired(now));
            spec.settle(s, &id, Outcome::Error(spec.timeout_error(total)))
        });
    }

    fn settle_effect(
        &mut self,
        kind: WorkKind,
        id: String,
        attempt: Option<u32>,
        outcome: Outcome,
        caller: &Caller,
    ) -> Result<(), SessionError> {
        let spec = kind.spec();
        self.try_then(|s| {
            if s.effect(kind, &id).is_none() && s.answer(kind, &id).is_some() {
                return s.settled_late(kind, &id, caller).map(|()| Vec::new());
            }
            spec.authorize(s, &id, caller)?;
            Ok(match spec.resolve(s, &id, attempt, caller)? {
                Settle::Live => spec.settle(s, &id, outcome),
                Settle::Drop => Vec::new(),
            })
        })
        .map(|_| ())
    }

    fn queue_decision(&mut self, trigger: Trigger) -> String {
        self.queue_decision_on(trigger, None)
    }

    fn queue_decision_on(&mut self, trigger: Trigger, branch: Option<String>) -> String {
        let decision_id = self.ids.next();
        self.emit(EventPayload::DecisionQueued(DecisionQueued {
            id: decision_id.clone(),
            trigger,
            branch,
            anchor: None,
        }));
        decision_id
    }

    fn raise_interrupt(
        &mut self,
        origin: InterruptOrigin,
        interrupt_id: String,
        reason: String,
        payload: serde_json::Value,
    ) {
        let scope = self.scope.clone();
        if self.on(&scope).active_interrupt_for().is_some() {
            return;
        }
        let anchor = self.leaf(&scope).map(str::to_string);
        let lane = self.lane(&scope);
        let held: Vec<EventPayload> = self
            .effects_of(WorkKind::Decision)
            .filter(|e| e.tracking.status() == EffectStatus::Pending)
            .filter(|e| self.lane(&e.branch) == lane)
            .map(|e| self.decision_dropped(&e.id))
            .collect();
        self.emit(EventPayload::SessionInterrupted(SessionInterrupted {
            node: None,
            interrupt_id,
            origin,
            reason,
            payload,
            anchor: anchor.clone(),
            branch: scope.into(),
        }));
        for dropped in held {
            self.emit(dropped);
        }
        self.void_llm_calls_for_interrupt(anchor);
    }

    fn deferred_turn(
        &self,
        target: &TurnTarget,
        queue: QueueMode,
        payload: &ClientPayload,
    ) -> Result<Option<String>, SessionError> {
        let deferrable = queue.holds()
            && matches!(
                payload,
                ClientPayload::Message(_) | ClientPayload::Append(_)
            );
        let TurnTarget::Open(turn_id) = target else {
            return Ok(None);
        };
        if !deferrable || self.open_turn().is_none() {
            return Ok(None);
        }
        self.turn_taken(turn_id)?;
        Ok(Some(turn_id.clone()))
    }

    fn action_turn(&self, turn: TurnTarget) -> Result<(TurnTarget, String), SessionError> {
        let own = match turn {
            TurnTarget::Open(id) | TurnTarget::Continue(id)
                if self.active_turn_id() != Some(id.as_str()) =>
            {
                id
            }
            _ => self.ids.next(),
        };
        if self.turn.is_none() {
            return Ok((TurnTarget::Open(own.clone()), own));
        }
        self.turn_taken(&own)?;
        Ok((TurnTarget::Detached, own))
    }

    fn turn_taken(&self, turn_id: &str) -> Result<(), SessionError> {
        if self.turn_completed(turn_id) {
            return Err(SessionError::TurnAlreadyCompleted {
                turn_id: turn_id.to_string(),
            });
        }
        if self.open_turn() == Some(turn_id) || self.queued_turn_ids().any(|t| t == turn_id) {
            return Err(SessionError::TurnAlreadyActive {
                turn_id: turn_id.to_string(),
            });
        }
        Ok(())
    }

    fn queued_turn_ids(&self) -> impl Iterator<Item = &str> {
        self.queued_decisions().into_iter().filter_map(|e| {
            let trigger = &e.decision()?.trigger;
            trigger
                .joining_turn_id()
                .unwrap_or(trigger.deferred_turn_id())
        })
    }

    fn begin_turn(
        &mut self,
        target: TurnTarget,
        metadata: BTreeMap<String, String>,
    ) -> Result<(), SessionError> {
        let turn_id = match target {
            TurnTarget::Detached => return Ok(()),
            TurnTarget::Continue(_) if self.active_turn_id().is_some() => return Ok(()),
            TurnTarget::Continue(id) | TurnTarget::Open(id) => id,
        };
        self.turn_taken(&turn_id)?;
        if let Some(active) = self.active_turn_id() {
            return Err(SessionError::TurnAlreadyActive {
                turn_id: active.to_string(),
            });
        }
        if self.ending().is_some() {
            self.then(|s| s.finalize_run(None));
        }
        self.emit(EventPayload::TurnStarted(TurnStarted { turn_id, metadata }));
        Ok(())
    }

    fn void_llm_calls_for_interrupt(&mut self, node: Option<String>) {
        let at = self.at(node.as_deref());
        let scope = self.scope.clone();
        let ids: Vec<String> = self
            .effects_of(WorkKind::LlmCall)
            .filter(|e| {
                matches!(
                    e.tracking.status(),
                    EffectStatus::Queued | EffectStatus::Pending
                )
            })
            .filter(|e| e.branch == scope)
            .filter(|e| at.anchor_on_path(e.asked_at.as_deref()))
            .map(|e| e.id.clone())
            .collect();
        for id in ids {
            self.emit(EventPayload::CallVoided(CallVoided {
                kind: WorkKind::LlmCall,
                id,
                node: None,
                reason: Default::default(),
            }));
        }
    }

    fn system(&self) -> Caller {
        Caller::System {
            tenant_id: self
                .owner
                .as_ref()
                .map(|o| o.tenant_id.clone())
                .unwrap_or_default(),
        }
    }

    fn apply_actions(
        &mut self,
        actions: Vec<Action>,
        decision_id: &str,
        answered: Option<Trigger>,
    ) {
        let system = self.system();
        let orphaned: Vec<String> = match &answered {
            Some(Trigger::CodemodeCalls { tool_calls, .. }) => tool_calls
                .iter()
                .map(|t| t.id.clone())
                .filter(|id| self.script_ask(id).is_none())
                .collect(),
            _ => Vec::new(),
        };
        for action in actions {
            let asked = match &action {
                Action::CallTool { id, .. }
                | Action::ToolResult { id, .. }
                | Action::ToolError { id, .. } => Some(id),
                Action::SpawnSubagent { tool_call_id, .. } => Some(tool_call_id),
                _ => None,
            };
            if asked.is_some_and(|id| orphaned.contains(id)) {
                continue;
            }
            if let Action::SpawnSubagent { tool_call_id, .. } = &action {
                if self.script_ask(tool_call_id).is_some() {
                    let id = tool_call_id.clone();
                    self.then(|s| {
                        effects::tool::answer_ask(s, &id, effects::tool::AskAnswer::Spawn)
                    });
                }
            }
            let scope = self.scope.clone();
            let _ = match action {
                Action::CallLlm {
                    id,
                    llm,
                    request,
                    stream,
                    retry,
                    handler,
                    format,
                    branch: Some(start),
                } => {
                    let messages = request.messages.clone();
                    match self.start_branch(start, messages) {
                        Ok(branch) => self.run_on(
                            BranchId::from(branch),
                            CommandPayload::RequestLlmCall {
                                call_id: id,
                                llm,
                                request: LlmRequest {
                                    messages: Vec::new(),
                                    ..request
                                },
                                stream,
                                retry,
                                handler,
                                format,
                            },
                            &system,
                        ),
                        Err(error) => {
                            self.refuse_call(&id, error);
                            Ok(())
                        }
                    }
                }
                Action::CloseBranch { id } => {
                    self.then(|s| {
                        s.close_branch(&id, RunEnd::Stopped, serde_json::Value::Null, None)
                    });
                    Ok(())
                }
                Action::PromoteBranch { id } => {
                    self.promote_branch(&id);
                    Ok(())
                }
                Action::ReplaceContext { .. } if !scope.is_main() => {
                    tracing::warn!("context.replace on a branch; ignored");
                    Ok(())
                }
                Action::Done { data } if !scope.is_main() => {
                    let branch = scope.name().unwrap_or_default().to_string();
                    self.then(|s| s.finish_branch(s.ids(), &branch, data, None));
                    Ok(())
                }
                Action::Fail { error } if !scope.is_main() => {
                    self.fail_branch(scope.name().unwrap_or_default(), error);
                    Ok(())
                }
                Action::ReplaceContext { summary, messages } => {
                    self.replace_context(summary, messages);
                    Ok(())
                }
                Action::Interrupt {
                    interrupt_id,
                    reason,
                    payload,
                } => {
                    self.raise_interrupt(InterruptOrigin::Frontend, interrupt_id, reason, payload);
                    Ok(())
                }
                Action::ResolveInterrupt {
                    interrupt_id,
                    payload,
                } => {
                    let allowed = self.open_interrupt(&interrupt_id).is_none_or(|open| {
                        InterruptOrigin::Machine.privilege() >= open.origin.privilege()
                    });
                    if !allowed {
                        tracing::warn!(
                            %interrupt_id,
                            "interrupt.resolve refused: the interrupt outranks the worker"
                        );
                        continue;
                    }
                    self.run_active(
                        CommandPayload::ResumeInterrupt {
                            interrupt_id,
                            payload,
                        },
                        &system,
                    )
                }
                Action::SyncConnector { path: id } => {
                    let named = self
                        .on(&scope)
                        .config()
                        .is_some_and(|c| self.state.servers_for(&c).iter().any(|m| m.path == id));
                    let settled = self.connection(&id).is_some()
                        && self
                            .tracking(WorkKind::ConnectorSync, &id.to_string())
                            .is_none_or(|t| !t.is_in_flight());
                    if !named || !settled {
                        tracing::warn!(
                            connection = %id,
                            named,
                            settled,
                            "connector.sync refused"
                        );
                        continue;
                    }
                    let config = self.view.on(&BranchId::MAIN).retry_config();
                    self.emit(EventPayload::ConnectorSyncRequested(
                        ConnectorSyncRequested {
                            node: None,
                            path: id,
                            attempt: 0,
                            retry: RetryPolicy::resolve(
                                None,
                                config.as_ref(),
                                RetryTarget::ConnectorSync,
                            ),
                        },
                    ));
                    Ok(())
                }
                Action::Done { data } => {
                    self.then(|s| s.void_turn_branches());
                    self.then(|s| s.close_open_calls(s.ids(), answered.as_ref()));
                    let cmd = if self.ending().is_some() {
                        CommandPayload::CompleteTurn
                    } else {
                        CommandPayload::FinishTurn { data }
                    };
                    self.run_active(cmd, &system)
                }
                Action::Fail { error } => {
                    self.then(|s| s.fail_run(&error));
                    Ok(())
                }
                Action::ToolError { id, error, .. } if self.script_ask(&id).is_some() => {
                    self.then(|s| {
                        effects::tool::answer_ask(
                            s,
                            &id,
                            effects::tool::AskAnswer::Refuse(error.message),
                        )
                    });
                    Ok(())
                }
                other => match other.into_command(decision_id) {
                    Some(cmd) => self.run_active(cmd, &system),
                    None => Ok(()),
                },
            };
        }
    }

    pub fn run(&mut self, cmd: CommandPayload, caller: &Caller) -> Result<(), SessionError> {
        match (self.agent_id.is_some(), cmd) {
            (
                false,
                CommandPayload::CreateSession {
                    agent_id,
                    owner,
                    worker_retry,
                    agent,
                    state,
                    worker,
                    events,
                },
            ) => {
                SessionState::ensure_tenant_matches(caller, &owner.tenant_id)?;
                if matches!(caller, Caller::Frontend { .. }) && !caller.owns(&owner) {
                    return Err(SessionError::SessionAccessDenied);
                }
                if agent.is_some()
                    || state.is_some()
                    || worker.as_ref().is_some_and(|w| w.url.is_some())
                {
                    SessionState::ensure_operator_or_system(caller)?;
                }
                self.emit(EventPayload::SessionCreated(Box::new(SessionCreated {
                    agent_id,
                    identity: owner,
                    worker_retry,
                    worker,
                    events,
                })));
                self.then(|s| {
                    s.write_response(
                        s.ids(),
                        Vec::new(),
                        state,
                        agent.map(|a| *a),
                        &BranchId::MAIN,
                        None,
                    )
                });
                self.queue_decision(Trigger::SessionStart);
            }
            (true, CommandPayload::CreateSession { .. }) => {
                return Err(SessionError::SessionAlreadyCreated)
            }
            (false, _) => return Err(SessionError::SessionNotCreated),
            (true, cmd) => self.run_active(cmd, caller)?,
        }
        self.schedule();
        Ok(())
    }

    fn run_active(&mut self, cmd: CommandPayload, caller: &Caller) -> Result<(), SessionError> {
        if let Some(owner) = self.owner.as_ref() {
            SessionState::ensure_tenant_matches(caller, &owner.tenant_id)?;
        }
        match cmd {
            CommandPayload::CreateSession { .. } => Err(SessionError::SessionAlreadyCreated),

            CommandPayload::SubmitClientPayload {
                payload,
                turn,
                queue,
                metadata,
            } => {
                self.ensure_owns_session(caller)?;
                let Some(payload) = self.drop_recorded(payload) else {
                    return Ok(());
                };
                let joins = queue == QueueMode::Join
                    && self.open_turn().is_some()
                    && matches!(
                        payload,
                        ClientPayload::Message(_) | ClientPayload::Append(_)
                    );
                let (turn, own_turn) = match joins || matches!(payload, ClientPayload::Action(_)) {
                    true => {
                        let (turn, own) = self.action_turn(turn)?;
                        (turn, Some(own))
                    }
                    false => (turn, None),
                };
                let action_waits = self.ending().is_some() && !joins;
                let deferred = self.deferred_turn(&turn, queue, &payload)?;
                if deferred.is_none() {
                    self.begin_turn(turn, metadata.clone())?;
                }
                let mode = match (joins, deferred.is_some()) {
                    (true, _) => QueueMode::Join,
                    (false, true) => queue,
                    (false, false) => QueueMode::Refuse,
                };
                let (events, turn) = {
                    let cx = self.cx();
                    cx.client_payload_events(
                        cx.ids(),
                        payload,
                        caller,
                        deferred.or(own_turn.clone()),
                        mode,
                        metadata,
                    )?
                };
                self.emit_all(events);
                match joins && self.ending().is_none() {
                    true => self.joining = turn,
                    false => self.waiting = turn.or(own_turn.filter(|_| action_waits)),
                }
                Ok(())
            }

            CommandPayload::SendMessage {
                message,
                stream: _,
                turn_id,
                parent_id: _,
            } => {
                SessionState::ensure_internal(caller)?;
                self.run_active(
                    CommandPayload::SubmitClientPayload {
                        payload: ClientPayload::Message(ClientMessage {
                            message,
                            stream: false,
                        }),
                        turn: turn_id.map_or(TurnTarget::Detached, TurnTarget::Open),
                        queue: QueueMode::Join,
                        metadata: BTreeMap::new(),
                    },
                    caller,
                )
            }

            CommandPayload::RequestLlmCall {
                call_id,
                llm,
                mut request,
                stream,
                retry,
                handler,
                format,
            } => {
                SessionState::ensure_internal(caller)?;
                if !request.messages.is_empty() {
                    let messages = std::mem::take(&mut request.messages);
                    let branch = match self.message_branch(&call_id, messages) {
                        Ok(branch) => branch,
                        Err(error) => {
                            self.refuse_call(&call_id, error);
                            return Ok(());
                        }
                    };
                    return self.run_on(
                        BranchId::from(branch),
                        CommandPayload::RequestLlmCall {
                            call_id,
                            llm,
                            request,
                            stream,
                            retry,
                            handler,
                            format,
                        },
                        caller,
                    );
                }
                let held = HeldCall {
                    id: call_id,
                    llm,
                    request,
                    stream,
                };
                if self.scope.is_main() && self.held_for_room(&held) {
                    return Ok(());
                }
                self.try_then(|s| {
                    effects::llm::request(
                        s,
                        held.id,
                        held.llm,
                        held.request,
                        held.stream,
                        retry,
                        handler,
                        format,
                        caller,
                    )
                })
                .map(|_| ())
            }

            CommandPayload::SettleEffect {
                kind,
                id,
                attempt,
                outcome,
            } => {
                let resolved = match (kind, &outcome) {
                    (WorkKind::Subagent, effects::Outcome::Agent { config }) => {
                        Some(config.clone())
                    }
                    _ => None,
                };
                self.settle_effect(kind, id.clone(), attempt, outcome, caller)?;
                let waits = self
                    .effect(WorkKind::Subagent, &id)
                    .is_some_and(|e| e.tracking.is_unsettled())
                    && self
                        .subagent(&id)
                        .and_then(|sa| sa.on_branch.as_ref())
                        .is_some_and(|on| on.resolves());
                if let Some(config) = resolved.filter(|_| waits) {
                    self.start_subagent_branch(&id, config);
                }
                Ok(())
            }

            CommandPayload::RequestSystem1Call {
                call_id,
                system1,
                request,
                retry,
            } => self
                .try_then(|s| {
                    effects::system1::request(s, call_id, system1, request, retry, caller)
                })
                .map(|_| ()),

            CommandPayload::RequestToolCall {
                tool_call_id,
                name,
                arguments,
                retry,
            } => self
                .try_then(|s| {
                    effects::tool::request(
                        s,
                        tool_call_id,
                        name,
                        arguments,
                        retry,
                        s.scope(),
                        caller,
                    )
                })
                .map(|_| ()),

            CommandPayload::RequestSubagent {
                session_id,
                agent_id,
                tool_call_id,
                message,
                retry,
                decision_id,
                mode,
                config,
            } => self
                .try_then(|s| {
                    effects::subagent::request(
                        s,
                        effects::subagent::Spawn {
                            tool_call_id,
                            agent_id,
                            session_id,
                            message,
                            retry,
                            decision_id,
                            mode,
                            config,
                        },
                        caller,
                    )
                })
                .map(|_| ()),

            CommandPayload::Interrupt {
                interrupt_id,
                reason,
                payload,
            } => {
                self.ensure_owns_session(caller)?;
                let origin = SessionState::caller_interrupt_origin(caller);
                self.raise_interrupt(origin, interrupt_id, reason, payload);
                Ok(())
            }

            CommandPayload::ResumeInterrupt {
                interrupt_id,
                payload,
            } => self.settle_effect(
                WorkKind::Interrupt,
                interrupt_id,
                None,
                Outcome::Resumed { payload },
                caller,
            ),

            CommandPayload::SubmitWorkerDecision {
                decision_id,
                transcript,
                actions,
                state,
                agent,
            } => {
                SessionState::ensure_worker_or_system(caller)?;
                match self
                    .tracking(WorkKind::Decision, &decision_id)
                    .map(|t| t.status())
                {
                    Some(EffectStatus::Pending) => {}
                    _ => return Ok(()),
                }
                let answered = self
                    .worker_decision(&decision_id)
                    .map(|d| d.trigger.clone());
                let scope = self.decision_branch(&decision_id).clone();
                let completed = EventPayload::DecisionCompleted(DecisionCompleted {
                    node: None,
                    id: decision_id.clone(),
                });
                if !scope.is_main() && self.open_run(&scope).is_none() {
                    self.emit(completed);
                    return Ok(());
                }
                let read = answered
                    .as_ref()
                    .and_then(|t| self.read_point(t, &scope).at);
                let on = scope.clone();
                self.then(|_| vec![completed])
                    .then(|s| s.write_response(s.ids(), transcript, state, agent, &on, read))
                    .then(|s| s.void_stranded_work(&scope));
                let outer = std::mem::replace(&mut self.scope, scope.clone());
                self.apply_actions(actions, &decision_id, answered);
                self.scope = outer;
                self.then(|s| effects::tool::unanswered(s));
                if let Some(branch) = scope.name().map(str::to_string) {
                    self.then(|s| s.quiet_branch(s.ids(), &branch));
                }
                Ok(())
            }

            CommandPayload::CancelSession { drop_queued } => {
                self.ensure_owns_session(caller)?;
                if !self.cancellable() {
                    return Ok(());
                }
                self.emit(EventPayload::SessionCancelled);
                self.then(|s| cancelled(s.close_open_calls(s.ids(), None)))
                    .then(|s| cancelled(s.cancel_run(s.ids(), drop_queued)));
                Ok(())
            }

            CommandPayload::FinishTurn { data } => self
                .try_then(|s| s.finish_turn_events(s.ids(), data, caller))
                .map(|_| ()),

            CommandPayload::CompleteTurn => self
                .try_then(|s| {
                    SessionState::ensure_internal(caller)?;
                    Ok(s.finalize_run(None))
                })
                .map(|_| ()),

            CommandPayload::Wake { now } => {
                SessionState::ensure_internal(caller)?;
                self.run_wake(now);
                Ok(())
            }
            CommandPayload::DeliveryFailed(undelivered) => {
                SessionState::ensure_internal(caller)?;
                self.delivery_failed(undelivered)
            }
            CommandPayload::WorkUnsent { unsent } => {
                SessionState::ensure_internal(caller)?;
                self.work_unsent(unsent);
                Ok(())
            }
            CommandPayload::DeliveryRecovered {
                subscription,
                through,
            } => {
                SessionState::ensure_internal(caller)?;
                self.delivery_recovered(subscription, through);
                Ok(())
            }
            CommandPayload::ResumeDelivery { subscription } => {
                SessionState::ensure_operator_or_system(caller)?;
                self.resume_delivery(subscription);
                Ok(())
            }
        }
    }

    fn run_wake(&mut self, now: DateTime<Utc>) {
        self.plan_now = now;
    }
}

mod authorize;
pub mod branch;
mod context;
mod delivery;
pub(crate) mod transcript;

impl View {
    fn void_stranded_work(&self, scope: &BranchId) -> Vec<EventPayload> {
        let path = self
            .leaf(scope)
            .map(|n| self.path_ids(n))
            .unwrap_or_default();
        let on_path = |anchor: Option<&str>| SessionState::anchored_on(&path, anchor);
        let mut events = self.void_effects_where(|e| {
            e.branch == *scope
                && crate::effects::stops(e.kind(), &e.tracking)
                && !on_path(e.question_id().or(e.asked_at.as_deref()))
        });
        for e in self.effects_of(WorkKind::Decision) {
            let Some(wd) = e.decision() else { continue };
            if wd.branch == *scope
                && matches!(
                    e.tracking.status(),
                    EffectStatus::Queued | EffectStatus::RetryScheduled
                )
                && !on_path(wd.anchor.as_deref())
            {
                events.push(self.decision_dropped(&e.id));
            }
        }
        events.extend(self.void_stranded_branches(scope));
        events
    }
}

/// Marks the work these events withdraw as cancelled.
fn cancelled(mut events: Vec<EventPayload>) -> Vec<EventPayload> {
    for event in &mut events {
        match event {
            EventPayload::CallVoided(p) => p.reason = Withdrawn::Cancelled,
            EventPayload::DecisionDropped(p) => p.reason = Withdrawn::Cancelled,
            _ => {}
        }
    }
    events
}

#[cfg(test)]
fn asked_as(payload: &super::state::EffectPayload, by: &EventPayload) -> bool {
    use super::state::EffectPayload as P;
    matches!(
        (payload, by),
        (P::LlmCall(_), EventPayload::LlmCallRequested(_))
            | (P::ToolCall(_), EventPayload::ToolCallRequested(_))
            | (P::Subagent, EventPayload::SubagentRequested(_))
            | (P::Interrupt, EventPayload::SessionInterrupted(_))
            | (P::System1Call, EventPayload::System1CallRequested(_))
            | (P::ConnectorSync, EventPayload::ConnectorSyncRequested(_))
            | (P::Decision(_), EventPayload::DecisionDispatched(_))
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod props;

#[cfg(test)]
mod traces;
