mod actions;

pub use actions::{Actions, command};

use actor_host::Run;
use serde_json::Value;
use substructure::{Branch, Call, CallId, DECIDE, Decision, Event, Outcome};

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
    /// order. Each is new to this decision.
    pub closed: Vec<Closed>,
    /// The branch was reset in the decision's range, which cancelled the
    /// calls made from nodes it took off the path.
    pub reset: bool,
    id: CallId,
    made: Vec<(Call, Value)>,
    ended: Vec<CallId>,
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
    /// Made from the branch's tip.
    from_tip: bool,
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
        Ok(Self::new(branch, decision.current, &context, &new))
    }

    /// The turn of request `id` on `branch`: `context` is what came before
    /// the decision's range, and `new` is the range.
    pub fn new(branch: Branch, id: CallId, context: &[Event], new: &[Event]) -> Self {
        let mut turn = Self {
            branch,
            request: None,
            closed: Vec::new(),
            reset: false,
            id,
            made: Vec::new(),
            ended: Vec::new(),
        };
        for event in context {
            turn.see(event);
        }
        for event in new {
            turn.see(event);
            match event {
                Event::CallClosed {
                    call,
                    outcome,
                    body,
                    attributes,
                    ..
                } if turn.under(call) => {
                    let made = turn.made.iter().find(|(made, _)| made.id == call.id);
                    let outcome_json = || serde_json::to_value(outcome).expect("plain data");
                    turn.closed.push(Closed {
                        call: call.clone(),
                        body: made.map_or(Value::Null, |(_, body)| body.clone()),
                        outcome: *outcome,
                        result: body.clone().unwrap_or_else(outcome_json),
                        attributes: attributes.clone(),
                        from_tip: call.from == turn.branch.tip,
                    });
                }
                Event::BranchReset { branch, .. } if branch == &turn.branch.name => {
                    turn.reset = true
                }
                _ => {}
            }
        }
        turn
    }

    fn see(&mut self, event: &Event) {
        match event {
            Event::CallOpened { call, body, .. } if call.id == self.id => {
                self.request = Some(body.clone())
            }
            Event::CallOpened { call, body, .. } if self.under(call) => {
                self.made.push((call.clone(), body.clone()))
            }
            Event::CallClosed { call, .. } if self.under(call) => self.ended.push(call.id.clone()),
            _ => {}
        }
    }

    fn under(&self, call: &Call) -> bool {
        call.parent.as_ref() == Some(&self.id) && call.kind != DECIDE
    }

    /// The model has been asked for this request.
    pub fn model_asked(&self) -> bool {
        self.made.iter().any(|(call, _)| call.kind == MODEL)
    }

    fn in_flight(&self) -> bool {
        let mut made = self.made.iter();
        made.any(|(call, _)| !self.ended.contains(&call.id))
    }
}

impl Closed {
    /// A model call's answer, or why it has none. None for any other call,
    /// and for one not made from the tip, which a reset left behind.
    pub fn answer(&self) -> Option<Result<Message, Value>> {
        if self.call.kind != MODEL || !self.from_tip {
            return None;
        }
        if self.outcome != Outcome::Ok {
            return Some(Err(self.result.clone()));
        }
        let answer = serde_json::from_value(self.result.clone());
        Some(answer.map_err(|_| "the model's answer is unreadable".into()))
    }

    /// A tool call's result, answering the `tool_call_id` it was made
    /// with: its parts, or its text. None for a call with no
    /// `tool_call_id`.
    pub fn tool_result(&self) -> Option<Message> {
        let id = self.body["tool_call_id"].as_str()?;
        let content = match serde_json::from_value(self.result.clone()) {
            Ok(parts) => parts,
            Err(_) => vec![Part::Text {
                text: text(&self.result),
            }],
        };
        Some(Message {
            role: Role::Tool,
            content,
            tool_call_id: Some(id.to_owned()),
            error: self.outcome != Outcome::Ok,
        })
    }
}

/// A request as a user message: its text, or a user message of text and
/// files.
pub fn user(request: &Value) -> Result<Message, String> {
    if let Value::String(text) = request {
        return Ok(Message::user(text));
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

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}
