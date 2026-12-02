use serde_json::{Value, json};
use substructure::{
    Action, BranchName, Call, CallId, Close, DECIDE, Event, NewCall, NodeId, Outcome,
};
use uuid::Uuid;

use crate::{Gate, Message, ModelCall, Part, ToolUse};

pub const MODEL: &str = "model";
pub const TOOL: &str = "tool";
/// A question for a person, answered by a client closing it.
pub const INTERRUPT: &str = "interrupt";

/// What `agent` with model call `template` does for request `current`.
/// `new` is the decision's range, and each close in it is acted on here
/// and never again; `context` is the turn before it. The model is asked
/// only when nothing is in flight, so one round of tool calls is open at
/// most. The worker adds the tools to each model call, and a tool call
/// runs on the server that offered it. `gate` may ask a person before a
/// tool runs.
pub fn decide(
    context: &[Event],
    new: &[Event],
    tip: Option<&NodeId>,
    current: &CallId,
    template: &ModelCall,
    agent: &str,
    gate: Option<&dyn Gate>,
) -> Vec<Action> {
    let turn = Turn::read(context.iter().chain(new), current);
    let Some((request, body)) = turn.request else {
        return Vec::new();
    };
    let act = Act {
        branch: &request.branch,
        current,
        template,
        agent,
        gate,
    };
    if !turn.made.iter().any(|(call, _)| call.kind == MODEL) {
        return act.ask(Message::user(text(body.clone())));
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
        let result = match call.kind.as_str() {
            MODEL if outcome != Outcome::Ok => {
                return vec![act.close(Outcome::Error, reason(outcome, body))];
            }
            MODEL if call.from == tip => {
                return match Option::clone(body).map(serde_json::from_value) {
                    Some(Ok(answer)) => act.answer(answer, turn.body(&call.id)),
                    _ => vec![act.close(Outcome::Error, json!("the model's answer is unreadable"))],
                };
            }
            TOOL => {
                let id = turn.body(&call.id)["id"].as_str().unwrap_or_default();
                Message {
                    error: outcome != Outcome::Ok,
                    ..Message::tool(id, text(reason(outcome, body)))
                }
            }
            INTERRUPT => {
                let asked = turn.body(&call.id)["tool"].clone();
                let (Ok(tool), Some(from)) = (serde_json::from_value(asked), &call.from) else {
                    return vec![act.close(Outcome::Error, json!("an interrupt is unreadable"))];
                };
                match act.answered(&tool, outcome, body) {
                    Ok(()) => {
                        actions.push(act.call(TOOL, from, json!(tool)));
                        continue;
                    }
                    Err(denied) => Message {
                        error: true,
                        ..Message::tool(tool.id, denied)
                    },
                }
            }
            _ => continue,
        };
        let node = new_id();
        actions.push(append(&node, &result));
        tip = Some(node);
    }
    let appended = |action: &Action| matches!(action, Action::Append { .. });
    if !actions.is_empty()
        && actions.iter().all(appended)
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
    agent: &'a str,
    gate: Option<&'a dyn Gate>,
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

    /// Appends the model's answer, then calls its tools, asking first for
    /// those the gate asks about, or closes the request with it. `model` is
    /// the body of the call it answers.
    fn answer(&self, answer: Message, model: &Value) -> Vec<Action> {
        let node = new_id();
        let mut actions = vec![append(&node, &answer)];
        for part in &answer.content {
            if let Part::ToolCall {
                id,
                name,
                arguments,
            } = part
            {
                let mut tools = model["tools"].as_array().into_iter().flatten();
                let offered = tools.find(|tool| tool["name"] == name.as_str());
                let tool = ToolUse {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    server: offered
                        .and_then(|tool| tool["server"].as_str())
                        .map(Into::into),
                };
                let ask = self.gate.and_then(|gate| gate.ask(self.agent, &tool));
                actions.push(match ask {
                    Some(ask) => self.call(INTERRUPT, &node, json!({"tool": tool, "ask": ask})),
                    None => self.call(TOOL, &node, json!(tool)),
                });
            }
        }
        if actions.len() == 1 {
            let body = serde_json::to_value(&answer).expect("plain data");
            actions.push(self.close(Outcome::Ok, body));
        }
        actions
    }

    /// Whether a closed interrupt lets `tool` run, or the text the model
    /// gets instead. Closing it any way but `ok` says no.
    fn answered(
        &self,
        tool: &ToolUse,
        outcome: Outcome,
        body: &Option<Value>,
    ) -> Result<(), String> {
        match (outcome, self.gate) {
            (Outcome::Ok, Some(gate)) => {
                gate.answer(self.agent, tool, body.as_ref().unwrap_or(&Value::Null))
            }
            (Outcome::Ok, None) => Ok(()),
            _ => Err(text(reason(outcome, body))),
        }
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

fn text(value: Value) -> String {
    match value {
        Value::String(text) => text,
        value => value.to_string(),
    }
}
