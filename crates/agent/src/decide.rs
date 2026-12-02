use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use serde_json::{Value, json};
use substructure::{Action, Branch, Call, CallId, Close, DECIDE, Event, NewCall, NodeId, Outcome};

use crate::{Message, ModelCall, Part};

pub const MODEL: &str = "model";
pub const TOOL: &str = "tool";

/// What the default worker does about `events` on `branch`. It acts only
/// on what the branch's tip has not caught up with, so events it acted on
/// before change nothing.
pub fn decide(events: &[Event], branch: &Branch, template: &ModelCall) -> Vec<Action> {
    let Some(current) = &branch.current else {
        return Vec::new();
    };
    let turn = Turn::read(events, branch, current, template);
    let actions = turn
        .start()
        .or_else(|| turn.answered())
        .or_else(|| turn.results());
    actions.unwrap_or_default()
}

/// The current request's events.
struct Turn<'a> {
    branch: &'a Branch,
    current: &'a Call,
    template: &'a ModelCall,
    /// The request's body, if it opened in these events.
    request: Option<&'a Value>,
    /// The model and tool calls made for it, in order.
    opened: Vec<&'a Call>,
    closed: Vec<(&'a Call, Outcome, &'a Option<Value>)>,
    /// The message at the tip, if it was appended in these events.
    tip: Option<Message>,
}

impl<'a> Turn<'a> {
    fn read(
        events: &'a [Event],
        branch: &'a Branch,
        current: &'a Call,
        template: &'a ModelCall,
    ) -> Self {
        let mut turn = Self {
            branch,
            current,
            template,
            request: None,
            opened: Vec::new(),
            closed: Vec::new(),
            tip: None,
        };
        let under = |call: &Call| call.parent.as_ref() == Some(&current.id) && call.kind != DECIDE;
        for event in events {
            match event {
                Event::CallOpened { call, body, .. } if call.id == current.id => {
                    turn.request = Some(body)
                }
                Event::CallOpened { call, .. } if under(call) => turn.opened.push(call),
                Event::CallClosed {
                    call,
                    outcome,
                    body,
                    ..
                } if under(call) => turn.closed.push((call, *outcome, body)),
                Event::NodeAppended { node, .. } if Some(&node.id) == branch.tip.as_ref() => {
                    turn.tip = serde_json::from_value(node.body.clone()).ok()
                }
                _ => {}
            }
        }
        turn
    }

    /// A new request: append it and call the model.
    fn start(&self) -> Option<Vec<Action>> {
        let request = self.request.filter(|_| self.opened.is_empty())?;
        Some(self.ask(Message::user(text(request.clone()))))
    }

    /// A model call closed. A failure fails the request. An answer from the
    /// tip is appended, then its tools are called, or it closes the request.
    fn answered(&self) -> Option<Vec<Action>> {
        let models = self.closed.iter().filter(|(call, ..)| call.kind == MODEL);
        for (call, outcome, body) in models {
            if *outcome != Outcome::Ok {
                return Some(vec![self.close(Outcome::Error, reason(*outcome, body))]);
            }
            if call.from == self.branch.tip {
                let answer = body
                    .as_ref()
                    .map(|body| serde_json::from_value(body.clone()));
                return Some(match answer {
                    Some(Ok(answer)) => self.answer(answer),
                    _ => {
                        vec![self.close(Outcome::Error, json!("the model's answer is unreadable"))]
                    }
                });
            }
        }
        None
    }

    /// Every tool call from the tip closed: append the results in call
    /// order and call the model.
    fn results(&self) -> Option<Vec<Action>> {
        let asked = self
            .tip
            .as_ref()?
            .content
            .iter()
            .filter_map(|part| match part {
                Part::ToolCall { id, .. } => Some(id),
                _ => None,
            });
        let round = self
            .opened
            .iter()
            .filter(|call| call.kind == TOOL && call.from == self.branch.tip);
        let mut results = Vec::new();
        for (call, id) in round.zip(asked) {
            let (_, outcome, body) = self
                .closed
                .iter()
                .find(|(closed, ..)| closed.id == call.id)?;
            results.push(Message {
                error: *outcome != Outcome::Ok,
                ..Message::tool(id.clone(), text(reason(*outcome, body)))
            });
        }
        let last = results.pop()?;
        let mut actions: Vec<Action> = results
            .iter()
            .map(|result| append(&NodeId(new_id()), result))
            .collect();
        actions.extend(self.ask(last));
        Some(actions)
    }

    /// Appends `message` and calls the model from it.
    fn ask(&self, message: Message) -> Vec<Action> {
        let node = NodeId(new_id());
        let body = serde_json::to_value(self.template).expect("plain data");
        vec![append(&node, &message), self.call(MODEL, &node, body)]
    }

    fn answer(&self, answer: Message) -> Vec<Action> {
        let node = NodeId(new_id());
        let mut actions = vec![append(&node, &answer)];
        for part in &answer.content {
            if let Part::ToolCall {
                name, arguments, ..
            } = part
            {
                let body = json!({"name": name, "arguments": arguments});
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
            id: CallId(new_id()),
            kind: kind.into(),
            branch: self.branch.name.clone(),
            from: Some(from.clone()),
            body,
            ..Default::default()
        })
    }

    fn close(&self, outcome: Outcome, body: Value) -> Action {
        Action::Close(Close {
            body: Some(body),
            ..Close::new(self.current.id.clone(), outcome)
        })
    }
}

fn append(node: &NodeId, message: &Message) -> Action {
    Action::Append {
        node: node.clone(),
        body: serde_json::to_value(message).expect("plain data"),
    }
}

/// A closed call's body, or its outcome when it has none.
fn reason(outcome: Outcome, body: &Option<Value>) -> Value {
    let outcome = || serde_json::to_value(outcome).expect("plain data");
    body.clone().unwrap_or_else(outcome)
}

fn text(value: Value) -> String {
    match value {
        Value::String(text) => text,
        value => value.to_string(),
    }
}

/// 128 random bits, from the keys std seeds its hashers with.
fn new_id() -> String {
    let random = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", random(), random())
}
