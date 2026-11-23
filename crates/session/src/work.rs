use std::fmt;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::command::{CommandPayload, Outcome};
use crate::connectors::{ConnectionPath, Requester};
use crate::decision::{LlmHandler, ToolHandler};
use crate::entry::{Command, CommandId};
use crate::events::{ConnectorTarget, EventPayload};
use crate::protocol::{
    DeferToolsStrategy, EffectKind, EffectStatus, LlmRequest, RetryPolicy, SessionOwner, Usage,
};
use crate::request::{PendingPrompt, WorkerDecisionRequest};
use crate::session::{Session, SessionEvent};
use crate::state::{EffectState, SessionStatus};
use crate::system1::{transcript_state, System1Request};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WorkId {
    pub kind: WorkKind,
    pub id: String,
    pub attempt: Option<u32>,
}

impl WorkId {
    pub fn new(kind: WorkKind, id: impl Into<String>, attempt: Option<u32>) -> Self {
        Self {
            kind,
            id: id.into(),
            attempt,
        }
    }

    pub fn settle_id(&self) -> CommandId {
        CommandId(format!("settle:{self}"))
    }
}

impl Work {
    pub fn id(&self) -> &WorkId {
        match self {
            Work::CallLlm { work, .. }
            | Work::CallSystem1 { work, .. }
            | Work::CallTool { work, .. }
            | Work::ListTools { work, .. }
            | Work::AskWorker { work, .. }
            | Work::StartSubagent { work, .. } => work,
        }
    }
}

impl fmt::Display for WorkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.attempt {
            Some(attempt) => write!(f, "{}:{}:{attempt}", self.kind.label(), self.id),
            None => write!(f, "{}:{}", self.kind.label(), self.id),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmCall {
    pub call_id: String,
    pub attempt: u32,
    pub llm: String,
    pub request: LlmRequest,
    pub defer_tools_strategy: DeferToolsStrategy,
    pub stream: bool,
    pub owner: SessionOwner,
    pub agent_id: String,
    pub turn_id: Option<String>,
    pub retry: RetryPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct System1Call {
    pub call_id: String,
    pub attempt: u32,
    pub system1: String,
    pub request: System1Request,
    pub owner: SessionOwner,
    pub agent_id: String,
    pub retry: RetryPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum ToolTarget {
    Remote {
        path: ConnectionPath,
        name: String,
        arguments: serde_json::Value,
        requester: Requester,
    },
    Local,
    /// Run a `run_code` script past the calls it already made. The runner
    /// reads the script from the session with [`Session::script`].
    Script,
}

pub use crate::codemode::{Script, ScriptRecord};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool_call_id: String,
    pub attempt: u32,
    pub target: ToolTarget,
    pub retry: RetryPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subagent {
    pub agent_id: String,
    pub retry: RetryPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    pub session_id: String,
    pub tenant_id: String,
    pub seq: u64,
    pub status: SessionStatus,
    pub agent_id: Option<String>,
    pub turn_id: Option<String>,
    pub cost: Decimal,
    pub first_event_at: Option<DateTime<Utc>>,
    pub last_event_at: Option<DateTime<Utc>>,
    pub wake_at: Option<DateTime<Utc>>,
    /// The first thing the user said, as a one-line title.
    /// The owner's subject id: who the session is with.
    pub user_id: Option<String>,
    pub turns: u64,
    pub running: bool,
    pub last_turn_failed: bool,
    pub usage: Usage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Work {
    CallLlm {
        work: WorkId,
        call: Box<LlmCall>,
    },
    CallSystem1 {
        work: WorkId,
        call: Box<System1Call>,
    },
    CallTool {
        work: WorkId,
        call: ToolCall,
    },
    ListTools {
        work: WorkId,
        path: ConnectionPath,
        requester: Requester,
        retry: RetryPolicy,
    },
    AskWorker {
        work: WorkId,
        request: Box<WorkerDecisionRequest>,
        prompt: Option<Box<PendingPrompt>>,
        seq: u64,
    },
    StartSubagent {
        work: WorkId,
        subagent: Box<Subagent>,
    },
}

impl Session {
    pub fn summary(&self) -> Summary {
        let state = &self.view;
        let meta = state.event_meta(self.last_event_at.unwrap_or_default());
        let running = state.open_turn().is_some();
        Summary {
            session_id: self.id.clone(),
            tenant_id: self.tenant_id.clone(),
            seq: self.seq,
            status: state.status.clone(),
            agent_id: state.agent_id.clone(),
            turn_id: state.turn_id().map(str::to_string),
            cost: meta.cost,
            first_event_at: self.first_event_at,
            last_event_at: self.last_event_at,
            wake_at: self.wake_at,
            user_id: state
                .owner
                .as_ref()
                .and_then(|o| o.requester.subject.as_ref())
                .map(|s| s.id.clone()),
            turns: state.turns + u64::from(running),
            running,
            last_turn_failed: state.last_turn_failed,
            usage: state.token_usage.clone(),
        }
    }

    pub fn open_work(&self) -> Result<Vec<Work>, crate::StoreError> {
        let state = &self.view;
        let work = state
            .effects
            .iter()
            .filter_map(|((kind, id), effect)| {
                let attempt = effect.tracking.retry.attempts;
                match kind {
                    WorkKind::LlmCall => self.llm(id, attempt),
                    WorkKind::System1Call => self.system1(id, attempt),
                    WorkKind::ToolCall => self.tool(id, attempt),
                    WorkKind::Subagent if effect.tracking.status() == EffectStatus::Pending => {
                        self.subagent(id)
                    }
                    WorkKind::Decision => {
                        let seq = self
                            .open(WorkKind::Decision, id, None)?
                            .decision()?
                            .built_at();
                        let (request, prompt) = self.resumed_request(id, seq)?;
                        Some(Work::AskWorker {
                            work: WorkId::new(WorkKind::Decision, id.clone(), Some(attempt)),
                            request: Box::new(request),
                            prompt: prompt.map(Box::new),
                            seq,
                        })
                    }
                    WorkKind::ConnectorSync => {
                        self.open(WorkKind::ConnectorSync, id, Some(attempt))?;
                        Some(Work::ListTools {
                            work: WorkId::new(WorkKind::ConnectorSync, id.clone(), Some(attempt)),
                            path: ConnectionPath::parse(id)?,
                            requester: Requester::of_owner(state.owner.as_ref()),
                            retry: effect.tracking.retry_policy.clone(),
                        })
                    }
                    _ => None,
                }
            })
            .collect();
        self.checked(work)
    }

    pub fn work(&self, events: &[SessionEvent]) -> Vec<Work> {
        let mut seen = std::collections::HashSet::new();
        events
            .iter()
            .flat_map(|event| self.work_for(event))
            .filter(|work| seen.insert(work.id().clone()))
            .collect()
    }

    fn work_for(&self, event: &SessionEvent) -> Vec<Work> {
        let state = &self.view;
        match &event.payload {
            EventPayload::LlmCallDispatched(d) => self.llm(&d.id, d.attempt).into_iter().collect(),
            EventPayload::System1CallDispatched(d) => {
                self.system1(&d.id, d.attempt).into_iter().collect()
            }
            EventPayload::ToolCallDispatched(d) => {
                self.tool(&d.id, d.attempt).into_iter().collect()
            }
            EventPayload::ToolCallCompleted(c) => self.script_resumed(&c.id).into_iter().collect(),
            EventPayload::ToolCallErrored(e) => self.script_resumed(&e.id).into_iter().collect(),
            EventPayload::InterruptResumed(_) => self.scripts_released(),
            EventPayload::ConnectorSyncRequested(req) => self
                .open(
                    WorkKind::ConnectorSync,
                    &req.path.to_string(),
                    Some(req.attempt),
                )
                .map(|_| Work::ListTools {
                    work: WorkId::new(
                        WorkKind::ConnectorSync,
                        req.path.to_string(),
                        Some(req.attempt),
                    ),
                    path: req.path.clone(),
                    requester: Requester::of_owner(state.owner.as_ref()),
                    retry: req.retry.clone(),
                })
                .into_iter()
                .collect(),
            EventPayload::DecisionDispatched(d) => self
                .open(WorkKind::Decision, &d.id, None)
                .and_then(|effect| {
                    let attempt = effect.tracking.retry.attempts;
                    let request =
                        self.decision_request(&d.id, event.seq, &event.meta, &event.span)?;
                    Some((attempt, request))
                })
                .map(|(attempt, (request, prompt))| Work::AskWorker {
                    work: WorkId::new(WorkKind::Decision, d.id.clone(), Some(attempt)),
                    request: Box::new(request),
                    prompt: prompt.map(Box::new),
                    seq: event.seq,
                })
                .into_iter()
                .collect(),
            EventPayload::SubagentDispatched(d) => self.subagent(&d.id).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    pub fn is_open(&self, work: &WorkId) -> bool {
        self.open(work.kind, &work.id, work.attempt).is_some()
    }

    fn open(&self, kind: WorkKind, id: &str, attempt: Option<u32>) -> Option<&EffectState> {
        let effect = self.view.effect(kind, id)?;
        let running = matches!(
            effect.tracking.status(),
            EffectStatus::Pending | EffectStatus::Running
        );
        let current = attempt.is_none_or(|a| a == effect.tracking.retry.attempts);
        (running && current).then_some(effect)
    }

    fn llm(&self, id: &str, attempt: u32) -> Option<Work> {
        let state = &self.view;
        let effect = self.open(WorkKind::LlmCall, id, Some(attempt))?;
        let call = effect.llm()?;
        if call.handler == LlmHandler::Worker {
            return None;
        }
        Some(Work::CallLlm {
            work: WorkId::new(WorkKind::LlmCall, id, Some(attempt)),
            call: Box::new(LlmCall {
                call_id: id.to_string(),
                attempt,
                llm: call.llm.clone(),
                request: state.call_request(id)?,
                defer_tools_strategy: call.defer_tools_strategy,
                stream: call.stream,
                owner: state.owner.clone()?,
                agent_id: state.agent_id.clone()?,
                turn_id: effect.turn.clone(),
                retry: effect.tracking.retry_policy.clone(),
            }),
        })
    }

    fn system1(&self, id: &str, attempt: u32) -> Option<Work> {
        let state = &self.view;
        let effect = self.open(WorkKind::System1Call, id, Some(attempt))?;
        let call = effect.system1()?;
        let mut request = call.request.clone();
        if request.state.is_none() {
            let transcript = state.at(effect.asked_at.as_deref()).transcript();
            request.state = Some(transcript_state(&transcript));
        }
        Some(Work::CallSystem1 {
            work: WorkId::new(WorkKind::System1Call, id, Some(attempt)),
            call: Box::new(System1Call {
                call_id: id.to_string(),
                attempt,
                system1: call.system1.clone(),
                request,
                owner: state.owner.clone()?,
                agent_id: state.agent_id.clone()?,
                retry: effect.tracking.retry_policy.clone(),
            }),
        })
    }

    fn tool(&self, id: &str, attempt: u32) -> Option<Work> {
        let state = &self.view;
        let effect = self.open(WorkKind::ToolCall, id, Some(attempt))?;
        let tc = effect.tool()?;
        let asked = effect.tool()?;
        if tc.handler != ToolHandler::Server {
            return None;
        }
        let target = match tc.target.as_ref()? {
            ConnectorTarget::Remote { path, remote_name } => ToolTarget::Remote {
                path: path.clone(),
                name: remote_name.clone(),
                arguments: serde_json::from_str(&asked.arguments)
                    .unwrap_or_else(|_| serde_json::json!({})),
                requester: Requester::of_owner(state.owner.as_ref()),
            },
            ConnectorTarget::Code { .. } if !state.script_runs(id) => return None,
            ConnectorTarget::Code { .. } => ToolTarget::Script,
            ConnectorTarget::Subagent => return None,
            _ => ToolTarget::Local,
        };
        Some(Work::CallTool {
            work: WorkId::new(WorkKind::ToolCall, id, Some(attempt)),
            call: ToolCall {
                tool_call_id: id.to_string(),
                attempt,
                target,
                retry: effect.tracking.retry_policy.clone(),
            },
        })
    }

    /// A script runs again once every call it made has settled.
    fn script_resumed(&self, id: &str) -> Option<Work> {
        let parent = self.view.effects_of(WorkKind::ToolCall).find(|e| {
            e.tool_state()
                .is_some_and(|t| t.script_made.iter().any(|m| m.id() == id && !m.open()))
        })?;
        self.tool(&parent.id, parent.tracking.retry.attempts)
    }

    /// The steps of scripts an interrupt held, now that it is resumed.
    fn scripts_released(&self) -> Vec<Work> {
        self.view
            .effects_of(WorkKind::ToolCall)
            .filter(|e| e.tool().and_then(|t| t.script_language()).is_some())
            .filter_map(|e| self.tool(&e.id, e.tracking.retry.attempts))
            .collect()
    }

    /// A `run_code` call's script and the calls it made, when it is ready to
    /// run again.
    pub fn script(&self, id: &str, limits: &crate::codemode::Limits) -> Option<Script> {
        let state = &self.view;
        let effect = self.open(WorkKind::ToolCall, id, None)?;
        if effect.tool()?.script_language().is_none() || !state.script_runs(id) {
            return None;
        }
        let arguments: serde_json::Value = serde_json::from_str(&effect.tool()?.arguments).ok()?;
        let mut read = 0;
        let mut spent = false;
        let calls = state
            .script_calls(id)
            .iter()
            .filter_map(|e| {
                let tc = e.tool()?;
                let asked = e.tool()?;
                let (name, arguments) = match tc.script.as_ref()?.called.as_ref() {
                    Some(called) => (called.name.clone(), called.arguments.clone()),
                    None => (asked.name.clone(), asked.arguments.clone()),
                };
                let (output, is_error) = e.tool_result().unwrap_or_default();
                read += output.len();
                spent |= read > limits.results;
                Some(match spent {
                    true => ScriptRecord {
                        name,
                        arguments,
                        ok: false,
                        output: crate::codemode::spent(limits.results),
                    },
                    false => ScriptRecord {
                        name,
                        arguments,
                        ok: !is_error,
                        output,
                    },
                })
            })
            .collect();
        Some(Script {
            version: crate::codemode::VERSION,
            language: effect.tool()?.script_language()?,
            code: arguments.get("code")?.as_str()?.to_string(),
            calls,
            spent,
            limits: limits.clone(),
            output: crate::codemode::OUTPUT,
            cpu_used_ms: effect.tool_state()?.script_cpu_ms,
            files: self
                .script_files(id)
                .into_iter()
                .map(|(file, _)| file)
                .collect(),
            file_bytes_used: effect.tool_state()?.script_file_bytes,
            seed: xxhash_rust::xxh3::xxh3_64(id.as_bytes()),
            now_ms: effect.tracking.started_at?.timestamp_millis(),
        })
    }

    /// The bundle skills whose files a `run_code` call's script may read: each
    /// one's name, its bundle, and its name in that bundle.
    pub fn script_skills(&self, id: &str) -> Vec<(String, String, String)> {
        let Some(effect) = self.view.effect(WorkKind::ToolCall, id) else {
            return Vec::new();
        };
        let Some(config) = self.view.at(effect.asked_at.as_deref()).config() else {
            return Vec::new();
        };
        config
            .named_skills()
            .into_iter()
            .filter(|s| s.source == crate::protocol::SkillSource::Bundle)
            .map(|s| (s.name, s.bundle.to_string(), s.skill.to_string()))
            .collect()
    }

    /// Whether a `run_code` call's first step stored its skills' files.
    pub fn skill_files_stored(&self, id: &str) -> bool {
        self.view
            .tool_state(id)
            .is_some_and(|t| t.script_skill_files.is_some())
    }

    /// Each file a `run_code` call's script may read, and the blob that holds
    /// it: the attachments on its branch, then the skills' files its first
    /// step stored. The script sees the files; only the runner sees the blobs.
    pub fn script_files(
        &self,
        id: &str,
    ) -> Vec<(crate::codemode::ScriptFile, crate::blob::BlobRef)> {
        let Some(effect) = self.view.effect(WorkKind::ToolCall, id) else {
            return Vec::new();
        };
        let attachments = crate::attachments::on_path(
            &self.view.at(effect.asked_at.as_deref()).message_tree(),
            self.view
                .tree
                .message_at(effect.asked_at.as_deref())
                .as_deref(),
        )
        .into_iter()
        .filter_map(|a| {
            let blob = crate::blob::BlobRef::parse(&a.uri)?;
            let file = crate::codemode::ScriptFile {
                id: a.id,
                mime: a.mime,
                size: a.size,
                skill: None,
            };
            Some((file, blob))
        });
        let skills = effect
            .tool_state()
            .and_then(|t| t.script_skill_files.clone())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|f| Some((f.file, crate::blob::BlobRef::parse(&f.uri)?)));
        attachments.chain(skills).collect()
    }

    fn subagent(&self, id: &str) -> Option<Work> {
        let effect = self.open(WorkKind::Subagent, id, None)?;
        let sa = effect
            .subagent()
            .filter(|sa| sa.on_branch.as_ref().is_some_and(|on| on.resolves()))?;
        Some(Work::StartSubagent {
            work: WorkId::new(WorkKind::Subagent, id, Some(effect.tracking.retry.attempts)),
            subagent: Box::new(Subagent {
                agent_id: sa.agent_id.clone(),
                retry: effect.tracking.retry_policy.clone(),
            }),
        })
    }
}

pub fn settle(work: &WorkId, tenant_id: &str, outcome: Outcome) -> Command {
    Command::system(
        work.settle_id(),
        tenant_id,
        CommandPayload::settle(work.kind, work.id.clone(), work.attempt, outcome),
    )
}

/// What kind of work the engine tracks: every [`EffectKind`], plus a decision
/// and a turn's end, which queue beside the calls and are swept the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    ToolCall,
    Subagent,
    LlmCall,
    /// Fetching one connection's tool list. Its `id` is the connection id.
    ConnectorSync,
    /// A worker decision.
    Decision,
    /// The turn's completion, which waits for the `turn.finished` decision to
    /// settle. Carries the turn id. Never swept, because it has no deadline.
    TurnEnd,
    /// A call to a `[system1.*]` block.
    System1Call,
    /// A question to a person. Open until it is resumed; its `id` is the
    /// interrupt id.
    Interrupt,
}

impl WorkKind {
    /// The kind as an open effect shows it, for work that is one.
    pub fn effect(self) -> Option<EffectKind> {
        Some(match self {
            WorkKind::ToolCall => EffectKind::ToolCall,
            WorkKind::Subagent => EffectKind::Subagent,
            WorkKind::LlmCall => EffectKind::LlmCall,
            WorkKind::ConnectorSync => EffectKind::ConnectorSync,
            WorkKind::System1Call => EffectKind::System1Call,
            WorkKind::Interrupt => EffectKind::Interrupt,
            WorkKind::Decision | WorkKind::TurnEnd => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            WorkKind::ToolCall => "tool_call",
            WorkKind::Subagent => "subagent",
            WorkKind::LlmCall => "llm_call",
            WorkKind::ConnectorSync => "connector_sync",
            WorkKind::Decision => "decision",
            WorkKind::TurnEnd => "turn_end",
            WorkKind::System1Call => "system1_call",
            WorkKind::Interrupt => "interrupt",
        }
    }
}
