use serde_json::{Value, json};
use substructure::{
    Action, BranchName, Call, CallId, Close, DECIDE, Event, NewCall, NodeId, Outcome,
};
use uuid::Uuid;

use crate::{Message, ModelCall, Part, Role};

pub const MODEL: &str = "model";
pub const TOOL: &str = "tool";

/// What the default worker does for request `current`. `new` is the
/// decision's range, and each close in it is acted on here and never
/// again; `context` is the turn before it.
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
        return act.ask(Message::user(text(body.clone())));
    }

    let closes: Vec<_> = new.iter().filter_map(|event| turn.closed(event)).collect();
    for (call, outcome, body) in closes.iter().filter(|(call, ..)| call.kind == MODEL) {
        if *outcome != Outcome::Ok {
            return vec![act.close(Outcome::Error, reason(*outcome, body))];
        }
        if call.from.as_ref() == tip {
            return match Option::clone(body).map(serde_json::from_value) {
                Some(Ok(answer)) => act.answer(answer),
                _ => vec![act.close(Outcome::Error, json!("the model's answer is unreadable"))],
            };
        }
    }

    let Some(round) = turn.round(tip) else {
        return Vec::new();
    };
    let mut actions = Vec::new();
    let mut tip = tip.cloned();
    for (call, outcome, body) in &closes {
        if call.kind != TOOL || call.from.as_ref() != Some(round) {
            continue;
        }
        let id = turn.body(&call.id)["id"].as_str().unwrap_or_default();
        let result = Message {
            error: *outcome != Outcome::Ok,
            ..Message::tool(id, text(reason(*outcome, body)))
        };
        let node = new_id();
        actions.push(append(&node, &result));
        tip = Some(node);
    }
    let mut round_calls = turn
        .made
        .iter()
        .filter(|(call, _)| call.kind == TOOL && call.from.as_ref() == Some(round));
    let done = round_calls.all(|(call, _)| turn.ended.contains(&&call.id));
    if done
        && !actions.is_empty()
        && let Some(tip) = tip
    {
        actions.push(act.call(MODEL, &tip, act.template()));
    }
    actions
}

/// What a turn's events say: the request, the calls made for it, which
/// have closed, and the nodes appended since it opened.
struct Turn<'a> {
    current: &'a CallId,
    request: Option<(&'a Call, &'a Value)>,
    made: Vec<(&'a Call, &'a Value)>,
    ended: Vec<&'a CallId>,
    appended: Vec<(&'a NodeId, Option<Role>)>,
}

impl<'a> Turn<'a> {
    fn read(events: impl Iterator<Item = &'a Event>, current: &'a CallId) -> Self {
        let mut turn = Self {
            current,
            request: None,
            made: Vec::new(),
            ended: Vec::new(),
            appended: Vec::new(),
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
                Event::NodeAppended { node, .. } => {
                    let role = node.body.get("role").cloned();
                    let role = role.and_then(|role| serde_json::from_value(role).ok());
                    turn.appended.push((&node.id, role));
                }
                _ => {}
            }
        }
        turn
    }

    fn under(&self, call: &Call) -> bool {
        call.parent.as_ref() == Some(self.current) && call.kind != DECIDE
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

    /// The last answer appended, while the tip is it or a result after it.
    /// Otherwise a reset moved the branch.
    fn round(&self, tip: Option<&NodeId>) -> Option<&'a NodeId> {
        let at = self
            .appended
            .iter()
            .rposition(|(_, role)| *role == Some(Role::Assistant))?;
        let since = &self.appended[at..];
        let answer = since[0].0;
        since
            .iter()
            .any(|(node, _)| Some(*node) == tip)
            .then_some(answer)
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

fn text(value: Value) -> String {
    match value {
        Value::String(text) => text,
        value => value.to_string(),
    }
}
