use serde_json::{Value, json};
use substructure::{
    Action, BranchName, Call, CallId, Close, DECIDE, Event, NewCall, NodeId, Outcome,
};
use uuid::Uuid;

use crate::{Message, ModelCall, Part, Role};

pub const MODEL: &str = "model";
pub const TOOL: &str = "tool";
/// A tool call answered from the blobs.
pub const BLOB: &str = "blob";

/// What an agent with model call `template` does for request `current`.
/// `new` is the decision's range, and each close in it is acted on here
/// and never again; `context` is the turn before it. The model is asked
/// only when nothing is in flight, so one round of tool calls is open at
/// most. A call of another kind under the request, such as another
/// worker's `interrupt`, is in flight until it ends, and its close is
/// otherwise ignored. A request's body is text, or a user message of text
/// and files, or the request fails. The worker adds the tools, and each
/// tool call's server.
pub fn decide(
    context: &[Event],
    new: &[Event],
    tip: Option<&NodeId>,
    current: &CallId,
    template: &ModelCall,
) -> Vec<Action> {
    let turn = Turn::read(context.iter().chain(new), current);
    let Some((request, body)) = turn.request else {
        return Vec::new();
    };
    let act = Act {
        branch: &request.branch,
        current,
        template,
    };
    if !turn.made.iter().any(|(call, _)| call.kind == MODEL) {
        return match asked(body) {
            Ok(message) => act.ask(message),
            Err(reason) => vec![act.close(Outcome::Error, json!(reason))],
        };
    }

    // A reset cancelled the calls made from nodes it took off the path.
    let reset = |event: &Event| matches!(event, Event::BranchReset { branch, .. } if branch == &request.branch);
    if new.iter().any(reset) {
        return match tip {
            Some(tip) if !turn.in_flight() => vec![act.call(MODEL, tip, act.template())],
            _ => Vec::new(),
        };
    }

    let mut actions = Vec::new();
    let mut tip = tip.cloned();
    for (call, outcome, body) in new.iter().filter_map(|event| turn.closed(event)) {
        if call.kind == MODEL {
            if outcome != Outcome::Ok {
                return vec![act.close(Outcome::Error, reason(outcome, body))];
            }
            if call.from == tip {
                return match Option::clone(body).map(serde_json::from_value) {
                    Some(Ok(answer)) => act.answer(answer),
                    _ => vec![act.close(Outcome::Error, json!("the model's answer is unreadable"))],
                };
            }
        } else if call.kind == TOOL || call.kind == BLOB {
            let id = turn.body(&call.id)["id"].as_str().unwrap_or_default();
            let result = Message {
                role: Role::Tool,
                content: parts(reason(outcome, body)),
                tool_call_id: Some(id.to_owned()),
                error: outcome != Outcome::Ok,
            };
            let node = new_id();
            actions.push(append(&node, &result));
            tip = Some(node);
        }
    }
    if !actions.is_empty()
        && !turn.in_flight()
        && let Some(tip) = tip
    {
        actions.push(act.call(MODEL, &tip, act.template()));
    }
    actions
}

/// What a turn's events say: the request, and the calls made for it and
/// which of them have ended.
struct Turn<'a> {
    current: &'a CallId,
    request: Option<(&'a Call, &'a Value)>,
    made: Vec<(&'a Call, &'a Value)>,
    ended: Vec<&'a CallId>,
}

impl<'a> Turn<'a> {
    fn read(events: impl Iterator<Item = &'a Event>, current: &'a CallId) -> Self {
        let mut turn = Self {
            current,
            request: None,
            made: Vec::new(),
            ended: Vec::new(),
        };
        for event in events {
            match event {
                Event::CallOpened { call, body, .. } if &call.id == current => {
                    turn.request = Some((call, body))
                }
                Event::CallOpened { call, body, .. } if turn.under(call) => {
                    turn.made.push((call, body))
                }
                Event::CallClosed { call, .. } if turn.under(call) => turn.ended.push(&call.id),
                _ => {}
            }
        }
        turn
    }

    fn under(&self, call: &Call) -> bool {
        call.parent.as_ref() == Some(self.current) && call.kind != DECIDE
    }

    fn in_flight(&self) -> bool {
        let mut made = self.made.iter();
        made.any(|(call, _)| !self.ended.contains(&&call.id))
    }

    fn closed(&self, event: &'a Event) -> Option<(&'a Call, Outcome, &'a Option<Value>)> {
        match event {
            Event::CallClosed {
                call,
                outcome,
                body,
                ..
            } if self.under(call) => Some((call, *outcome, body)),
            _ => None,
        }
    }

    fn body(&self, id: &CallId) -> &Value {
        let made = self.made.iter().find(|(call, _)| &call.id == id);
        made.map_or(&Value::Null, |(_, body)| body)
    }
}

struct Act<'a> {
    branch: &'a BranchName,
    current: &'a CallId,
    template: &'a ModelCall,
}

impl Act<'_> {
    fn template(&self) -> Value {
        serde_json::to_value(self.template).expect("plain data")
    }

    /// Appends `message` and calls the model from it.
    fn ask(&self, message: Message) -> Vec<Action> {
        let node = new_id();
        vec![
            append(&node, &message),
            self.call(MODEL, &node, self.template()),
        ]
    }

    /// Appends the model's answer, then calls its tools, or closes the
    /// request with it.
    fn answer(&self, answer: Message) -> Vec<Action> {
        let node = new_id();
        let mut actions = vec![append(&node, &answer)];
        for part in &answer.content {
            if let Part::ToolCall {
                id,
                name,
                arguments,
            } = part
            {
                let body = json!({"id": id, "name": name, "arguments": arguments});
                actions.push(self.call(TOOL, &node, body));
            }
        }
        if actions.len() == 1 {
            let body = serde_json::to_value(&answer).expect("plain data");
            actions.push(self.close(Outcome::Ok, body));
        }
        actions
    }

    fn call(&self, kind: &str, from: &NodeId, body: Value) -> Action {
        Action::Call(NewCall {
            id: CallId(Uuid::new_v4().to_string()),
            kind: kind.into(),
            branch: self.branch.clone(),
            from: Some(from.clone()),
            body,
            ..Default::default()
        })
    }

    fn close(&self, outcome: Outcome, body: Value) -> Action {
        Action::Close(Close {
            body: Some(body),
            ..Close::new(self.current.clone(), outcome)
        })
    }
}

fn append(node: &NodeId, message: &Message) -> Action {
    Action::Append {
        node: node.clone(),
        body: serde_json::to_value(message).expect("plain data"),
    }
}

fn new_id() -> NodeId {
    NodeId(Uuid::new_v4().to_string())
}

/// A closed call's body, or its outcome when it has none.
fn reason(outcome: Outcome, body: &Option<Value>) -> Value {
    let outcome = || serde_json::to_value(outcome).expect("plain data");
    body.clone().unwrap_or_else(outcome)
}

fn asked(body: &Value) -> Result<Message, &'static str> {
    if let Value::String(text) = body {
        return Ok(Message::user(text));
    }
    let allowed = |part: &Part| matches!(part, Part::Text { .. } | Part::Blob { .. });
    match serde_json::from_value::<Message>(body.clone()) {
        Ok(message)
            if message.role == Role::User
                && message.tool_call_id.is_none()
                && !message.error
                && message.content.iter().all(allowed) =>
        {
            Ok(message)
        }
        _ => Err("a request is text, or a user message of text and files"),
    }
}

/// A tool's close body: a list of parts, or text.
fn parts(body: Value) -> Vec<Part> {
    match serde_json::from_value(body.clone()) {
        Ok(parts) => parts,
        Err(_) => vec![Part::Text { text: text(body) }],
    }
}

fn text(value: Value) -> String {
    match value {
        Value::String(text) => text,
        value => value.to_string(),
    }
}
