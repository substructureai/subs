use super::{decision_queued, fail, mismatched, void_events, KindSpec, Outcome, SettleError};
use crate::codemode;
use crate::command::SessionError;
use crate::connectors::ConnectionPath;
use crate::cx::Cx;
use crate::decision::{ToolHandler, Trigger};
use crate::events::*;
use crate::ids::Ids;
use crate::protocol::{
    ConnectorToolKind, ErrorCode, ErrorInfo, SkillSource, StoredResult, CALL_TOOL, SKILL,
    TOOL_SEARCH,
};
use crate::protocol::{RetryOverride, RetryPolicy};
use crate::schedule::Dep;
use crate::state::View;
use crate::state::{inner_arguments, At, BranchId, CallTarget, EffectKind, SessionState};
use crate::tool_contract::{classify_arguments, declared_tool, output_violation, DeclaredTool};
use crate::Caller;

pub struct ToolSpec;

impl KindSpec for ToolSpec {
    fn kind(&self) -> EffectKind {
        EffectKind::ToolCall
    }

    /// An interrupt holds the calls a script makes, as it holds decisions.
    fn park(&self, state: &View, id: &str) -> Option<Dep> {
        let effect = state.effect(EffectKind::ToolCall, id)?;
        effect.tool()?.script.as_ref()?;
        let interrupt = state.anchor_interrupt(effect.asked_at.as_deref())?;
        Some(Dep::InterruptResumed {
            interrupt_id: interrupt.interrupt_id.clone(),
        })
    }

    fn authorize(
        &self,
        state: &SessionState,
        id: &str,
        caller: &Caller,
    ) -> Result<(), SessionError> {
        let tc = state.tool_call(id).ok_or(SessionError::EffectNotFound)?;
        state.check_tool_call_caller(tc, caller)
    }

    fn settle(&self, state: &Cx<'_>, id: &str, outcome: Outcome) -> Vec<EventPayload> {
        match outcome {
            Outcome::Tool { result } => {
                let name = state
                    .tool_call(id)
                    .map(|t| t.name.clone())
                    .unwrap_or_default();
                match state
                    .declared_output_schema(id, &name)
                    .and_then(|schema| output_violation(&schema, &result.rendered()))
                {
                    Some(v) => fail(
                        self,
                        state,
                        id,
                        &SettleError::new(
                            ErrorInfo::new(
                                ErrorCode::InvalidResponse,
                                crate::prompts::errors::output_violation(&v),
                            )
                            .with_param("output"),
                            false,
                        ),
                    ),
                    None => finished(state, id, name, result),
                }
            }
            Outcome::Script {
                known,
                calls,
                cpu_ms,
                file_bytes,
                skill_files,
            } => script_step(state, id, known, calls, (cpu_ms, file_bytes), skill_files),
            Outcome::Error(e) => fail(self, state, id, &e),
            other => mismatched(self.kind(), &other),
        }
    }

    fn errored(&self, state: &SessionState, id: &str, e: &SettleError) -> Option<EventPayload> {
        Some(EventPayload::ToolCallErrored(ToolCallErrored {
            node: None,
            id: id.to_string(),
            name: name_of(state, id),
            error: e.error.clone(),
            retryable: e.retryable,
        }))
    }

    fn terminal(&self, state: &Cx<'_>, id: &str, e: &SettleError) -> Vec<EventPayload> {
        let mut events = Vec::new();
        if !in_script(state, id) {
            events.extend(void_script(state, id));
            events.push(decision_queued(
                state.ids(),
                Trigger::ToolFinished {
                    id: id.to_string(),
                    ok: false,
                    name: name_of(state, id),
                    result: None,
                    error: Some(e.error.clone()),
                },
            ));
        }
        if let (Some(auth), Some(target)) = (e.auth, connector_target(state, id)) {
            events.push(EventPayload::ConnectorAuthFailed(ConnectorAuthFailed {
                path: target,
                auth,
            }));
        }
        events
    }

    fn dispatch(&self, state: &Cx<'_>, id: &str) -> Vec<EventPayload> {
        let Some(effect) = state.effect(EffectKind::ToolCall, id) else {
            return void_events(EffectKind::ToolCall, id.to_string());
        };
        vec![EventPayload::ToolCallDispatched(ToolCallDispatched {
            id: id.to_string(),
            attempt: effect.tracking.retry.attempts,
        })]
    }

    fn execute_trigger(&self, state: &SessionState, id: &str) -> Option<Trigger> {
        let effect = state.effect(EffectKind::ToolCall, id)?;
        effect.tool().filter(|t| t.handler == ToolHandler::Worker)?;
        let asked = effect.tool()?;
        Some(Trigger::ToolExecute {
            id: id.to_string(),
            name: asked.name.clone(),
            arguments: asked.arguments.clone(),
            attempt: effect.tracking.retry.attempts,
            deadline: effect.tracking.deadline,
        })
    }

    fn retry(&self, state: &SessionState, id: &str) -> Vec<EventPayload> {
        let Some(effect) = state.effect(EffectKind::ToolCall, id) else {
            return Vec::new();
        };
        let (t, Some(tc), Some(asked)) = (&effect.tracking, effect.tool(), effect.tool()) else {
            return Vec::new();
        };
        vec![EventPayload::ToolCallRequested(ToolCallRequested {
            node: None,
            id: id.to_string(),
            attempt: t.retry.attempts,
            name: asked.name.clone(),
            arguments: asked.arguments.clone(),
            handler: tc.handler,
            target: tc.target.clone(),
            retry: t.retry_policy.clone(),
            script: tc.script.clone(),
            branch: effect.branch.clone().into(),
        })]
    }
}

fn in_script(state: &SessionState, id: &str) -> bool {
    state.tool_call(id).is_some_and(|t| t.script.is_some())
}

/// A call its script made settles without the model hearing of it. A skill
/// a script loads answers with the declarations of the tools it names, so
/// the script can log them with its instructions.
fn finished(state: &Cx<'_>, id: &str, name: String, result: StoredResult) -> Vec<EventPayload> {
    if in_script(state, id) {
        let result = match name == SKILL && !result.is_error {
            true => with_skill_tools(state, id, result),
            false => result,
        };
        return vec![EventPayload::ToolCallCompleted(ToolCallCompleted {
            node: None,
            id: id.to_string(),
            name,
            result,
        })];
    }
    let mut events = void_script(state, id);
    events.extend(complete(state.ids(), id.to_string(), name, result));
    events
}

fn with_skill_tools(state: &View, id: &str, mut result: StoredResult) -> StoredResult {
    let Some(tc) = state.tool_call(id) else {
        return result;
    };
    let anchor = state
        .effect(EffectKind::ToolCall, id)
        .and_then(|e| e.asked_at.clone());
    let Some(asked) = state.tool_call(id) else {
        return result;
    };
    let named = argument(&asked.arguments, "name").unwrap_or_default();
    let tools = state.at(anchor.as_deref()).skill_tools(&named);
    let language = tc
        .script
        .as_ref()
        .and_then(|s| state.tool_call(&s.parent))
        .and_then(|parent| parent.script_language())
        .unwrap_or_default();
    let tools: Vec<&crate::protocol::LlmTool> = tools.iter().collect();
    if let Some(block) = codemode::declarations(language, &tools) {
        result.content.push(crate::protocol::StoredContent::Text {
            text: crate::prompts::codemode::skill_tools(&block),
        });
    }
    result
}

/// A script's calls still open when its `run_code` call ends.
fn void_script(state: &SessionState, parent: &str) -> Vec<EventPayload> {
    state
        .script_calls(parent)
        .iter()
        .filter(|m| m.open())
        .flat_map(|m| void_events(EffectKind::ToolCall, m.id().to_string()))
        .collect()
}

fn script_step(
    state: &Cx<'_>,
    parent: &str,
    known: u32,
    calls: Vec<ScriptCall>,
    (cpu_ms, file_bytes): (u64, u64),
    skill_files: Option<Vec<codemode::StoredFile>>,
) -> Vec<EventPayload> {
    let made = state.script_calls(parent);
    let stale = made.len() != known as usize
        || made.iter().any(|m| m.open())
        || !state.script_asked(parent).is_empty();
    let is_script = state
        .tool_call(parent)
        .is_some_and(|t| t.script_language().is_some());
    if stale || !is_script {
        return Vec::new();
    }
    let asked: Vec<ScriptAsk> = calls
        .into_iter()
        .zip(known + 1..)
        .map(|(call, seq)| ScriptAsk {
            id: state.ids().next(),
            seq,
            name: call.name,
            arguments: call.arguments,
        })
        .collect();
    let trigger = Trigger::CodemodeCalls {
        id: parent.to_string(),
        tool_calls: asked.iter().map(ScriptAsk::tool_call).collect(),
    };
    vec![
        EventPayload::ToolCallStepped(ToolCallStepped {
            id: parent.to_string(),
            cpu_ms,
            file_bytes,
            skill_files,
            asked,
        }),
        decision_queued(state.ids(), trigger),
    ]
}

/// How a decision answers a call a script asked for.
pub enum AskAnswer {
    /// Run it, as named here or as asked.
    Run(Option<(String, String)>),
    /// End it with this reason, as `tool.error` does.
    Refuse(String),
    /// A subagent answers it.
    Spawn,
}

pub fn answer_ask(state: &View, id: &str, answer: AskAnswer) -> Vec<EventPayload> {
    let Some((parent, ask)) = state.script_ask(id) else {
        return Vec::new();
    };
    let script = ScriptCaller {
        parent: parent.to_string(),
        seq: ask.seq,
        called: None,
    };
    let asked = ScriptCall {
        name: ask.name.clone(),
        arguments: ask.arguments.clone(),
    };
    let (run, target) = match answer {
        AskAnswer::Run(run) => (run, None),
        AskAnswer::Refuse(reason) => (None, Some(ConnectorTarget::Refused { reason })),
        AskAnswer::Spawn => (None, Some(ConnectorTarget::Subagent)),
    };
    let run = run.unwrap_or_else(|| (asked.name.clone(), asked.arguments.clone()));
    vec![scripted(state, id.to_string(), script, asked, run, target)]
}

/// Ends with an error each call a script asked for that nothing can answer
/// any more: no decision about it waits, and no interrupt holds it.
pub fn unanswered(state: &View) -> Vec<EventPayload> {
    let triggers: Vec<&Trigger> = state
        .effects_of(EffectKind::Decision)
        .filter_map(|e| Some(&e.decision()?.trigger))
        .collect();
    if triggers
        .iter()
        .any(|t| matches!(t, Trigger::InterruptResumed { .. }))
    {
        return Vec::new();
    }
    let deciding: Vec<&str> = triggers
        .iter()
        .filter_map(|t| match t {
            Trigger::CodemodeCalls { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    state
        .effects_of(EffectKind::ToolCall)
        .filter(|e| !deciding.contains(&e.id.as_str()))
        .filter(|e| !state.anchor_parked(e.asked_at.as_deref()))
        .flat_map(|e| {
            e.tool_state()
                .map(|t| t.script_asked.clone())
                .unwrap_or_default()
        })
        .flat_map(|ask| {
            answer_ask(
                state,
                &ask.id,
                AskAnswer::Refuse(crate::prompts::codemode::not_run(&ask.name)),
            )
        })
        .collect()
}

/// A call a script asked for, as `(name, arguments)` says to run it. The
/// script's records keep what it `asked`, so a replay matches.
fn scripted(
    state: &View,
    id: String,
    script: ScriptCaller,
    asked: ScriptCall,
    (name, arguments): (String, String),
    target: Option<ConnectorTarget>,
) -> EventPayload {
    let parent = state.effect(EffectKind::ToolCall, &script.parent);
    let anchor = parent.and_then(|e| e.asked_at.clone());
    let branch = parent.map(|e| e.branch.clone()).unwrap_or_default();
    let here = match parent.map(|e| &e.branch).filter(|b| !b.is_main()) {
        Some(branch) => state.on(branch),
        None => state.at(anchor.as_deref()),
    };
    let config = here.config();
    let tools = here.connector_tools().tools;
    let reach = codemode::reach(&name, config.as_ref(), &tools);
    let spawns = tools
        .iter()
        .any(|t| t.name == name && t.kind == ConnectorToolKind::Subagent);
    let searchable = here.searchable_tools();
    let near: Vec<&str> = match reach {
        codemode::Reach::Unknown => crate::connectors::filter::closest(
            &searchable,
            &name,
            config
                .as_ref()
                .map(crate::protocol::AgentConfig::defer_settings)
                .unwrap_or_default()
                .max_matches,
        ),
        _ => Vec::new(),
    };
    let invalid = searchable.iter().find(|t| t.name == name).and_then(|t| {
        classify_arguments(&arguments, t.input.as_ref())
            .error()
            .map(|error| ConnectorTarget::Refused {
                reason: crate::prompts::errors::invalid_arguments(error),
            })
    });
    let target = invalid
        .or(target)
        .or_else(|| match reach.refusal(&name, &near) {
            Some(reason) => Some(ConnectorTarget::Refused { reason }),
            None if reach == codemode::Reach::Search => Some(ConnectorTarget::ScriptSearch),
            None if spawns => Some(ConnectorTarget::Refused {
                reason: crate::prompts::codemode::subagent_not_started(&name),
            }),
            None => None,
        });
    let called = asked;
    let mut call = requested(state, id, name, arguments, None, Some(script), &branch);
    if let Some(script) = call.script.as_mut() {
        script.called =
            (call.name != called.name || call.arguments != called.arguments).then_some(called);
    }
    if let Some(target) = target {
        call.handler = ToolHandler::Server;
        call.retry = match target {
            ConnectorTarget::Subagent => codemode::retry(),
            _ => RetryPolicy::no_retry(),
        };
        call.target = Some(target);
    }
    EventPayload::ToolCallRequested(call)
}

fn name_of(state: &SessionState, id: &str) -> String {
    state
        .tool_call(id)
        .map(|t| t.name.clone())
        .unwrap_or_default()
}

fn connector_target(state: &SessionState, id: &str) -> Option<ConnectionPath> {
    state
        .tool_call(id)
        .and_then(|t| t.target.as_ref())
        .and_then(|t| match t {
            ConnectorTarget::Remote { path, .. } => Some(path.clone()),
            _ => None,
        })
}

pub fn complete(ids: &Ids, id: String, name: String, result: StoredResult) -> Vec<EventPayload> {
    vec![
        EventPayload::ToolCallCompleted(ToolCallCompleted {
            node: None,
            id: id.clone(),
            name: name.clone(),
            result: result.clone(),
        }),
        decision_queued(
            ids,
            Trigger::ToolFinished {
                id,
                ok: true,
                name,
                result: Some(result),
                error: None,
            },
        ),
    ]
}

pub fn request(
    state: &View,
    tool_call_id: String,
    name: String,
    arguments: String,
    retry: Option<RetryOverride>,
    branch: &BranchId,
    caller: &Caller,
) -> Result<Vec<EventPayload>, SessionError> {
    SessionState::ensure_internal(caller)?;
    if state.script_ask(&tool_call_id).is_some() {
        return Ok(answer_ask(
            state,
            &tool_call_id,
            AskAnswer::Run(Some((name, arguments))),
        ));
    }
    if state.has_effect(EffectKind::ToolCall, &tool_call_id)
        || answered_unrecorded(state, &tool_call_id, branch)
    {
        return Ok(Vec::new());
    }
    let call = requested(
        state,
        tool_call_id,
        name,
        arguments,
        retry.as_ref(),
        None,
        branch,
    );
    Ok(vec![EventPayload::ToolCallRequested(call)])
}

/// Whether a call is answered and its result has not reached `branch` yet.
fn answered_unrecorded(state: &View, id: &str, branch: &BranchId) -> bool {
    let answers = state.tree.answers(id);
    if !answers
        .iter()
        .any(|n| n.fact.answer() == Some((EffectKind::ToolCall, id)))
    {
        return false;
    }
    let path = state
        .pointer(branch)
        .map(|leaf| state.path_ids(&leaf))
        .unwrap_or_default();
    !answers
        .iter()
        .any(|n| n.message().is_some() && path.contains(n.id()))
}

fn requested(
    state: &View,
    id: String,
    name: String,
    arguments: String,
    retry: Option<&RetryOverride>,
    script: Option<ScriptCaller>,
    branch: &BranchId,
) -> ToolCallRequested {
    let here = state.on(branch);
    let (name, arguments) = engine_call(here, name, arguments);
    let engine_tool = here
        .connector_tool(&name)
        .filter(|t| t.kind != ConnectorToolKind::Subagent);
    let locked = here.locked_tools().contains_key(&name);
    let in_code_mode = here.config().is_some_and(|c| c.codemode.is_some());
    let (name, arguments, handler, target) = match engine_tool {
        _ if in_code_mode && script.is_none() && name != crate::protocol::RUN_CODE => {
            let reason = crate::prompts::codemode::javascript::call_from_code(&name);
            (
                name,
                arguments,
                ToolHandler::Server,
                Some(ConnectorTarget::Refused { reason }),
            )
        }
        _ if locked => (
            name,
            arguments,
            ToolHandler::Server,
            Some(ConnectorTarget::Locked),
        ),
        Some(tool) if tool.kind == ConnectorToolKind::Call => unwrap_call(here, name, arguments),
        Some(tool) if tool.kind == ConnectorToolKind::Code => {
            let target = match argument(&arguments, "code") {
                Some(_) => ConnectorTarget::Code {
                    language: here.config().and_then(|c| c.codemode).unwrap_or_default(),
                },
                None => ConnectorTarget::Refused {
                    reason: crate::prompts::codemode::code_missing(&name),
                },
            };
            (name, arguments, ToolHandler::Server, Some(target))
        }
        Some(tool) if tool.kind == ConnectorToolKind::Attachment => (
            name,
            arguments,
            ToolHandler::Server,
            Some(ConnectorTarget::Attachment),
        ),
        Some(tool) if tool.kind == ConnectorToolKind::Skill => {
            let named = argument(&arguments, "name").unwrap_or_default();
            let config = here.config();
            let found = config.as_ref().and_then(|c| c.named_skill(&named));
            let (plugin, skill) = match &found {
                Some(s) => (s.bundle, s.skill),
                None => crate::engine_tools::split_skill(&named),
            };
            let target = ConnectorTarget::Skill {
                plugin: plugin.to_string(),
                skill: skill.to_string(),
            };
            match found.map(|s| s.source) {
                Some(SkillSource::Worker) => (name, arguments, ToolHandler::Worker, None),
                _ => (name, arguments, ToolHandler::Server, Some(target)),
            }
        }
        Some(tool) => {
            let target = match tool.connector {
                Some(path) => ConnectorTarget::Remote {
                    path,
                    remote_name: tool.remote_name,
                },
                None => ConnectorTarget::Find,
            };
            (name, arguments, ToolHandler::Server, Some(target))
        }
        None => (name.clone(), arguments, here.tool_handler(&name), None),
    };
    let retry = match target {
        Some(ConnectorTarget::Code { .. }) => codemode::retry(),
        _ => RetryPolicy::resolve(retry, here.retry_config().as_ref(), handler.retry_target()),
    };
    ToolCallRequested {
        node: None,
        id,
        attempt: 0,
        name,
        arguments,
        handler,
        target,
        retry,
        script,
        branch: branch.clone().into(),
    }
}

/// `call_tool` that names `tool_search` or `skill` is that tool's call, as it
/// is for any other tool.
fn engine_call(state: At<'_, '_>, name: String, arguments: String) -> (String, String) {
    if name != CALL_TOOL {
        return (name, arguments);
    }
    let raw: serde_json::Value = serde_json::from_str(&arguments).unwrap_or_default();
    match raw.get("name").and_then(|v| v.as_str()) {
        Some(named)
            if [TOOL_SEARCH, SKILL].contains(&named) && state.connector_tool(named).is_some() =>
        {
            (named.to_string(), inner_arguments(&raw))
        }
        _ => (name, arguments),
    }
}

fn unwrap_call(
    here: At<'_, '_>,
    name: String,
    arguments: String,
) -> (String, String, ToolHandler, Option<ConnectorTarget>) {
    let named = argument(&arguments, "name").unwrap_or_default();
    let target = here
        .call_tool_fault(&arguments)
        .is_none()
        .then(|| here.call_tool_target(&named))
        .flatten();
    let Some(target) = target else {
        return (
            name,
            arguments,
            ToolHandler::Server,
            Some(ConnectorTarget::Call),
        );
    };
    let inner = inner_arguments(&serde_json::from_str(&arguments).unwrap_or_default());
    match target {
        CallTarget::Connector(tool) => match tool.connector {
            Some(path) => (
                tool.name.clone(),
                inner,
                ToolHandler::Server,
                Some(ConnectorTarget::Remote {
                    path,
                    remote_name: tool.remote_name,
                }),
            ),
            None => (
                name,
                arguments,
                ToolHandler::Server,
                Some(ConnectorTarget::Call),
            ),
        },
        CallTarget::Declared(tool) => (tool.name, inner, ToolHandler::declared(tool.handler), None),
        CallTarget::Subagent(_) => (
            name,
            arguments,
            ToolHandler::Server,
            Some(ConnectorTarget::Call),
        ),
    }
}

fn argument(arguments: &str, key: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(arguments)
        .ok()?
        .get(key)?
        .as_str()
        .map(str::to_string)
}

impl SessionState {}

impl View {
    /// The output schema `name` declares, for this call: a script's call is
    /// made against the tool as code mode declares it, the model's against
    /// the tools its call sent.
    fn declared_output_schema(&self, tool_call_id: &str, name: &str) -> Option<serde_json::Value> {
        let effect = self.effect(EffectKind::ToolCall, tool_call_id)?;
        if effect.tool()?.script.is_some() {
            return self
                .at(effect.asked_at.as_deref())
                .searchable_tools()
                .into_iter()
                .find(|t| t.name == name)?
                .output;
        }
        let tree = self.message_tree();
        let path = tree.path_to(tree.head_id.as_deref()?);
        match declared_tool(tool_call_id, name, &path, |id| self.tools_sent(id)) {
            DeclaredTool::Declared(tool) => tool.output,
            _ => None,
        }
    }
}
