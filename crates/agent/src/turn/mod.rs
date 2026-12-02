mod actions;

pub use actions::{Actions, command};

use actor_host::Run;
use serde::Deserialize;
use serde_json::Value;
use substructure::{BRANCH, Branch, Call, CallId, DECIDE, Decision, Event, Outcome};

use crate::error::say;
use crate::{MODEL, Message, Part, Role};

/// What a decision is about: its branch, its request, and the calls under
/// the request that closed in the decision's range.
pub struct Turn {
    /// The branch as it is now. Its `worker` names the agent.
    pub branch: Branch,
    /// The request's body, once it has opened.
    pub request: Option<Value>,
    /// The calls under the request that closed in the decision's range, in
    /// order, but for those made before the branch was last reset, whose
    /// results no longer fit its path, and those the request's own
    /// decisions closed, which knew. Each is new to this decision.
    pub closed: Vec<Closed>,
    /// The requests waiting in the branch's queue, oldest first, with their
    /// bodies.
    pub queued: Vec<(Call, Value)>,
    /// Before anything is made under the request, the tool calls at the
    /// branch's tip left with no result, as when a request is cancelled
    /// while they run. Read only by [`Turn::read`].
    pub unanswered: Vec<String>,
    id: CallId,
    made: Vec<(Call, Value)>,
    ended: Vec<CallId>,
    decisions: Vec<CallId>,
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
    pub fn read(run: &Run) -> Result<Self, String> {
        let decision: Decision = serde_json::from_value(run.body.clone()).map_err(say)?;
        let (host, session) = (&run.host, &run.session);
        let branch = host.branch(session, &decision.branch).map_err(say)?;
        let branch = branch.ok_or("the branch is gone")?;
        let Some((start, _)) = host.opened(session, &decision.current).map_err(say)? else {
            return Ok(Self::new(branch, decision.current, &[], &[]));
        };
        let events = |since, until| {
            let events = host.events(session, since, until, Some(&branch.name));
            events.map_err(say)
        };
        let context = events(start, decision.since)?;
        let new = events(decision.since, decision.until)?;
        let mut turn = Self::new(branch, decision.current, &context, &new);
        if let Some(tip) = turn.branch.tip.as_ref().filter(|_| turn.made.is_empty()) {
            let path = host.path(session, tip).map_err(say)?;
            turn.unanswered = unanswered(path.into_iter().rev().map(|node| node.body))?;
        }
        Ok(turn)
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
        let current = |closed: &Closed| current.iter().any(|(call, _)| call.id == closed.call.id);
        turn.closed.retain(current);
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
    /// A model call's answer, or why it has none. None for any other call.
    pub fn answer(&self) -> Option<Result<Message, Value>> {
        if self.call.kind != MODEL {
            return None;
        }
        if self.outcome != Outcome::Ok {
            return Some(Err(self.result.clone()));
        }
        let answer = serde_json::from_value(self.result.clone());
        Some(answer.map_err(|_| "the model's answer is unreadable".into()))
    }

    /// A tool call's result, answering the `tool_call_id` it was made
    /// with: its parts, the text parts of a message such as a subagent's
    /// answer, or its text. None for a call with no `tool_call_id`.
    pub fn tool_result(&self) -> Option<Message> {
        let id = self.body["tool_call_id"].as_str()?;
        let text_parts = |answer: Message| {
            let parts = answer.content.into_iter();
            parts
                .filter(|part| matches!(part, Part::Text { .. }))
                .collect()
        };
        let content = Vec::<Part>::deserialize(&self.result)
            .or_else(|_| Message::deserialize(&self.result).map(text_parts))
            .unwrap_or_else(|_| vec![Part::text(text(&self.result))]);
        Some(Message {
            role: Role::Tool,
            content,
            tool_call_id: Some(id.to_owned()),
            error: self.outcome != Outcome::Ok,
        })
    }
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

/// The tool calls of the last answer on a path, read back from its end,
/// that no tool result after it answers.
fn unanswered(back: impl Iterator<Item = Value>) -> Result<Vec<String>, String> {
    let mut answered = Vec::new();
    for body in back {
        let message: Message = serde_json::from_value(body).map_err(say)?;
        if message.role != Role::Tool {
            let calls = message.tool_calls().into_iter().map(|(id, ..)| id);
            let calls = calls.filter(|id| !answered.iter().any(|done| done == id));
            return Ok(calls.map(str::to_owned).collect());
        }
        answered.extend(message.tool_call_id);
    }
    Ok(Vec::new())
}

pub fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}
