mod actions;

pub use actions::{Actions, command};

use std::sync::Arc;

use actor_host::{Host, Run};
use serde::Deserialize;
use serde_json::Value;
use substructure::{BRANCH, Branch, Call, CallId, DECIDE, Decision, Event, NodeId, Outcome};

use crate::error::say;
use crate::{CONTEXT_OVERFLOW, MODEL, Message, Part, Role, Usage};

/// What a decision is about: its branch, its request, and the calls under
/// the request that closed in the decision's range.
pub struct Turn {
    /// The branch as it is now. Its `worker` names the agent.
    pub branch: Branch,
    /// The request's body, once it has opened.
    pub request: Option<Value>,
    /// The calls under the request that closed in the decision's range, in
    /// order, but for those the request's own decisions closed, which knew.
    /// [`Turn::read`] keeps a tool result only if it answers one of
    /// `unanswered`, once; any other call is kept only if it was made after
    /// the branch was last reset.
    /// Each is new to this decision.
    pub closed: Vec<Closed>,
    /// The requests waiting in the branch's queue, oldest first, with their
    /// bodies.
    pub queued: Vec<(Call, Value)>,
    /// The tool calls of the last answer on the branch's path that no
    /// result after it answers, as [`Turn::keep_answers`] sets them.
    pub unanswered: Vec<String>,
    id: CallId,
    made: Vec<(Call, Value)>,
    ended: Vec<CallId>,
    decisions: Vec<CallId>,
    overflows: usize,
    /// Where [`Turn::read`] read it from.
    session: Option<(Arc<Host>, String)>,
}

/// A call under the request that closed.
pub struct Closed {
    pub call: Call,
    /// What it was made with.
    pub body: Value,
    pub outcome: Outcome,
    /// Its close body, or its outcome when it has none.
    pub result: Value,
    /// Its close attributes, such as a model's token counts.
    pub attributes: Option<Value>,
}

impl Turn {
    /// The turn of the decision `run` asks for, read from where its request
    /// opened.
    pub async fn read(run: &Run) -> Result<Self, String> {
        let decision: Decision = serde_json::from_value(run.body.clone()).map_err(say)?;
        let (host, session) = (&run.host, &run.session);
        let branch = host.branch(session, &decision.branch).await.map_err(say)?;
        let branch = branch.ok_or("the branch is gone")?;
        let opened = host.opened(session, &decision.current).await.map_err(say)?;
        let Some((start, _)) = opened else {
            return Ok(Self::new(branch, decision.current, &[], &[]));
        };
        let events = async |since, until| {
            let events = host.events(session, since, until, Some(&branch.name));
            events.await.map_err(say)
        };
        let context = events(start, decision.since).await?;
        let new = events(decision.since, decision.until).await?;
        let mut turn = Self::new(branch, decision.current, &context, &new);
        turn.keep_answers(unanswered(host, session, turn.branch.tip.clone()).await?);
        turn.session = Some((host.clone(), session.clone()));
        Ok(turn)
    }

    /// Sets `unanswered`, and keeps of the tool results in `closed` only
    /// those that answer one of them, each once.
    pub fn keep_answers(&mut self, unanswered: Vec<String>) {
        let mut open = unanswered.clone();
        self.closed.retain(|closed| {
            let Some(id) = closed.body["tool_call_id"].as_str() else {
                return true;
            };
            let at = open.iter().position(|open| open == id);
            at.map(|at| open.remove(at)).is_some()
        });
        self.unanswered = unanswered;
    }

    /// The turn of request `id` on `branch`: `context` is what came before
    /// the decision's range, and `new` is the range.
    pub fn new(branch: Branch, id: CallId, context: &[Event], new: &[Event]) -> Self {
        let mut turn = Self {
            branch,
            request: None,
            closed: Vec::new(),
            queued: Vec::new(),
            unanswered: Vec::new(),
            id,
            made: Vec::new(),
            ended: Vec::new(),
            decisions: Vec::new(),
            overflows: 0,
            session: None,
        };
        let mut requests = Vec::new();
        // How many of the calls made came before the last reset.
        let mut stale = 0;
        let events = context.iter().map(|event| (event, false));
        for (event, is_new) in events.chain(new.iter().map(|event| (event, true))) {
            match event {
                Event::CallOpened { call, body, .. } if call.id == turn.id => {
                    turn.request = Some(body.clone())
                }
                Event::CallOpened { call, .. }
                    if call.kind == DECIDE && call.parent.as_ref() == Some(&turn.id) =>
                {
                    turn.decisions.push(call.id.clone())
                }
                Event::CallOpened { call, body, .. }
                    if call.kind == BRANCH && call.branch == turn.branch.name =>
                {
                    requests.push((call.clone(), body.clone()))
                }
                Event::CallOpened { call, body, .. } if turn.under(call) => {
                    turn.made.push((call.clone(), body.clone()))
                }
                Event::CallClosed {
                    call,
                    outcome,
                    body,
                    attributes,
                    by,
                    ..
                } if turn.under(call) => {
                    turn.ended.push(call.id.clone());
                    if call.kind == MODEL && body.as_ref().is_some_and(overflowed) {
                        turn.overflows += 1;
                    }
                    if by.as_ref().is_some_and(|by| turn.decisions.contains(by)) {
                        continue;
                    }
                    let made = turn.made.iter().find(|(made, _)| made.id == call.id);
                    let outcome_json = || serde_json::to_value(outcome).expect("plain data");
                    turn.closed.extend(is_new.then(|| Closed {
                        call: call.clone(),
                        body: made.map_or(Value::Null, |(_, body)| body.clone()),
                        outcome: *outcome,
                        result: body.clone().unwrap_or_else(outcome_json),
                        attributes: attributes.clone(),
                    }));
                }
                Event::BranchReset { branch, .. } if branch == &turn.branch.name => {
                    stale = turn.made.len()
                }
                _ => {}
            }
        }
        let current = &turn.made[stale..];
        let fits = |closed: &Closed| {
            closed.body.get("tool_call_id").is_some()
                || current.iter().any(|(call, _)| call.id == closed.call.id)
        };
        turn.closed.retain(fits);
        let queue = &turn.branch.queue;
        requests.retain(|(request, _)| queue.iter().any(|call| call.id == request.id));
        turn.queued = requests;
        turn
    }

    fn under(&self, call: &Call) -> bool {
        call.parent.as_ref() == Some(&self.id) && call.kind != DECIDE
    }

    /// The model has been asked for this request.
    pub fn model_asked(&self) -> bool {
        self.made.iter().any(|(call, _)| call.kind == MODEL)
    }

    /// A summary has been asked for, to compact the branch.
    pub fn compacted(&self) -> bool {
        self.made.iter().any(|(_, body)| summarises(body))
    }

    /// How many of the request's model calls failed as too long for the
    /// model's context.
    pub fn overflows(&self) -> usize {
        self.overflows
    }

    /// The messages on the branch's path, the whole of it. Refused for a
    /// turn not read from a host.
    pub async fn path(&self) -> Result<Vec<Message>, String> {
        let (host, session) = self.session.as_ref().ok_or("the turn has no host")?;
        let Some(tip) = &self.branch.tip else {
            return Ok(Vec::new());
        };
        let nodes = host.path(session, tip).await.map_err(say)?;
        let messages = nodes
            .into_iter()
            .map(|node| Message::deserialize(node.body));
        let messages = messages.filter_map(Result::ok);
        Ok(messages.collect())
    }

    /// How deep the branch is: the `depth` its request was called with,
    /// as a subagent's is, or 0.
    pub fn depth(&self) -> u64 {
        let depth = self
            .request
            .as_ref()
            .and_then(|request| request["depth"].as_u64());
        depth.unwrap_or(0)
    }

    fn in_flight(&self) -> Vec<(Call, Value)> {
        let made = self.made.iter();
        let open = made.filter(|(call, _)| !self.ended.contains(&call.id));
        open.cloned().collect()
    }
}

impl Closed {
    /// A model call's answer, or why it has none: the failure's message.
    /// None for any other call.
    pub fn answer(&self) -> Option<Result<Message, Value>> {
        if self.call.kind != MODEL {
            return None;
        }
        if self.outcome != Outcome::Ok {
            let message = self.result.get("message").filter(|m| m.is_string());
            return Some(Err(message.unwrap_or(&self.result).clone()));
        }
        let answer = serde_json::from_value(self.result.clone());
        Some(answer.map_err(|_| "the model's answer is unreadable".into()))
    }

    /// A model call's token counts.
    pub fn usage(&self) -> Option<Usage> {
        let counts = self
            .attributes
            .as_ref()
            .filter(|_| self.call.kind == MODEL)?;
        Usage::deserialize(counts).ok()
    }

    /// A model call failed as too long for the model's context.
    pub fn overflowed(&self) -> bool {
        self.call.kind == MODEL && overflowed(&self.result)
    }

    /// A summary's text, or why there is none. None for any other call.
    pub fn summary(&self) -> Option<Result<String, Value>> {
        if !summarises(&self.body) {
            return None;
        }
        if self.outcome != Outcome::Ok {
            return Some(Err(self.result.clone()));
        }
        Some(Ok(said(&self.result)))
    }

    /// A tool call's result, answering the `tool_call_id` it was made
    /// with, as [`content`] reads it. None for a call with no
    /// `tool_call_id`.
    pub fn tool_result(&self) -> Option<Message> {
        let id = self.body["tool_call_id"].as_str()?;
        Some(Message {
            role: Role::Tool,
            content: content(&self.result),
            tool_call_id: Some(id.to_owned()),
            error: self.outcome != Outcome::Ok,
        })
    }
}

/// A request body that asks for a summary.
pub fn summarises(body: &Value) -> bool {
    body["compact"] == true
}

/// A failed model call's close body: too long for the model's context.
fn overflowed(body: &Value) -> bool {
    body["code"] == CONTEXT_OVERFLOW
}

/// A close body's text, as [`content`] reads it, a text part a line.
pub fn said(body: &Value) -> String {
    let parts = content(body);
    let text = parts.iter().filter_map(|part| match part {
        Part::Text { text, .. } => Some(text.as_str()),
        _ => None,
    });
    text.collect::<Vec<_>>().join("\n")
}

/// The messages on the path `run`'s call was made from.
pub async fn path(run: &Run) -> Result<Vec<Message>, String> {
    let Some(tip) = &run.call.from else {
        return Ok(Vec::new());
    };
    let nodes = run.host.path(&run.session, tip).await.map_err(say)?;
    let messages = nodes
        .into_iter()
        .map(|node| serde_json::from_value(node.body));
    messages.collect::<Result<_, _>>().map_err(say)
}

/// A request as a user message: its text, a subagent call's task, a
/// detached subagent's answer, or a user message of text and files.
pub fn user(request: &Value) -> Result<Message, String> {
    if let Value::String(text) = request {
        return Ok(Message::user(text));
    }
    if let Some(result) = request.get("subagent") {
        let handle = result["handle"].as_str().unwrap_or_default();
        let text = result["text"].as_str().unwrap_or_default();
        return Ok(Message::user(match result["outcome"] == "ok" {
            true => format!("Subagent {handle} finished:\n\n{text}"),
            false => format!("Subagent {handle} failed: {text}"),
        }));
    }
    if request.get("tool_call_id").is_some() {
        let task = request["arguments"]["task"].as_str();
        return task.map(Message::user).ok_or("a task is text".into());
    }
    let allowed = |part: &Part| matches!(part, Part::Text { .. } | Part::Blob { .. });
    match serde_json::from_value::<Message>(request.clone()) {
        Ok(message)
            if message.role == Role::User
                && message.tool_call_id.is_none()
                && !message.error
                && message.content.iter().all(allowed) =>
        {
            Ok(message)
        }
        _ => Err("a request is text, or a user message of text and files".into()),
    }
}

/// The tool calls of the last answer on the path to `tip` that no tool
/// result after it answers, read back from the tip a node at a time. A node
/// that is not a message is passed over.
async fn unanswered(
    host: &Host,
    session: &str,
    tip: Option<NodeId>,
) -> Result<Vec<String>, String> {
    let mut answered = Vec::new();
    let mut next = tip;
    while let Some(id) = next {
        let node = host.node(session, &id).await.map_err(say)?;
        let node = node.ok_or_else(|| format!("no node {id}"))?;
        next = node.parent;
        let Ok(message) = Message::deserialize(&node.body) else {
            continue;
        };
        if message.role != Role::Tool {
            let calls = message.tool_calls().into_iter().map(|(id, ..)| id);
            let calls = calls.filter(|id| !answered.iter().any(|done| done == id));
            return Ok(calls.map(str::to_owned).collect());
        }
        answered.extend(message.tool_call_id);
    }
    Ok(Vec::new())
}

/// A close body as content: its parts, the text parts of a message such as
/// a subagent's answer, or its text.
fn content(result: &Value) -> Vec<Part> {
    let text_parts = |answer: Message| {
        let parts = answer.content.into_iter();
        let text = parts.filter(|part| matches!(part, Part::Text { .. }));
        text.collect()
    };
    Vec::<Part>::deserialize(result)
        .or_else(|_| Message::deserialize(result).map(text_parts))
        .unwrap_or_else(|_| vec![Part::text(text(result))])
}

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}
