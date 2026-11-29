#![allow(dead_code)]

use serde_json::{Value, json};
use substructure::{
    Action, Actor, Call, CallId, Close, Command, Decision, Event, Move, NewCall, NodeId, Outcome,
    Refused, Time,
};

pub type Session = Actor;

/// A session with a `main` branch, made at position 0.
pub fn session() -> Session {
    let mut session = Actor::new();
    act(&mut session, "main", Action::Move(create("main", None))).unwrap();
    session
}

pub fn apply(
    session: &mut Session,
    _branch: &str,
    command: Command,
) -> Result<Vec<Event>, Refused> {
    let facts = session.apply(Time(0), command)?;
    Ok(facts.iter().map(|fact| fact.event.clone()).collect())
}

pub fn act(session: &mut Session, branch: &str, action: Action) -> Result<Vec<Event>, Refused> {
    apply(session, branch, Command::Act(action))
}

/// Sends `new` from outside and returns the id it opened as.
pub fn send(session: &mut Session, new: NewCall) -> CallId {
    let branch = new.branch.0.clone();
    let events = act(session, &branch, Action::Send(new)).unwrap();
    opened(&events)[0].clone()
}

/// Sends a branch call from outside, such as a person's message.
pub fn turn(session: &mut Session, label: &str, branch: &str) -> CallId {
    send(session, call(label, "branch", branch))
}

pub fn deciding(session: &Session, branch: &str) -> CallId {
    let branch = session.branch(&branch.into()).expect("the branch exists");
    branch.deciding.clone().expect("an open decision")
}

pub fn decide(
    session: &mut Session,
    branch: &str,
    actions: Vec<Action>,
) -> Result<Vec<Event>, Refused> {
    let call = deciding(session, branch);
    apply(session, branch, Command::Decide { call, actions })
}

pub fn close(
    session: &mut Session,
    branch: &str,
    call: &CallId,
    outcome: Outcome,
) -> Result<Vec<Event>, Refused> {
    let close = Close::new(call.clone(), outcome);
    act(session, branch, Action::Close(close))
}

pub fn call(label: &str, kind: &str, branch: &str) -> NewCall {
    NewCall {
        label: label.into(),
        kind: kind.into(),
        branch: branch.into(),
        from: None,
        trace: None,
        body: Value::Null,
        deadline: None,
    }
}

pub fn append(label: &str) -> Action {
    Action::Append {
        label: label.into(),
        body: json!(label),
    }
}

pub fn create(branch: &str, tip: Option<&NodeId>) -> Move {
    Move {
        branch: branch.into(),
        tip: tip.cloned(),
        worker: Some("default".into()),
    }
}

/// What `label` names in the command scoped by `scope`.
pub fn id(scope: &CallId, label: &str) -> CallId {
    CallId(format!("{scope}/{label}"))
}

pub fn node(scope: &CallId, label: &str) -> NodeId {
    NodeId(format!("{scope}/{label}"))
}

pub fn serving(session: &Session, branch: &str) -> Option<CallId> {
    session.branch(&branch.into()).unwrap().serving.clone()
}

pub fn mailbox(session: &Session, branch: &str) -> Vec<CallId> {
    session.branch(&branch.into()).unwrap().mailbox.clone()
}

pub fn path(session: &Session, branch: &str) -> Vec<NodeId> {
    let tip = session.branch(&branch.into()).unwrap().tip.clone();
    let path = tip.map(|tip| session.path(&tip)).unwrap_or_default();
    path.into_iter().map(|node| node.id.clone()).collect()
}

pub fn events(session: &Session) -> Vec<Event> {
    let log = session.log(0, None, None);
    log.map(|(_, fact)| fact.event.clone()).collect()
}

pub fn opened(events: &[Event]) -> Vec<CallId> {
    let opened = events.iter().filter_map(|event| match event {
        Event::CallOpened { call, .. } => Some(call.id.clone()),
        _ => None,
    });
    opened.collect()
}

pub fn closed(events: &[Event]) -> Vec<(CallId, Outcome)> {
    let closed = events.iter().filter_map(|event| match event {
        Event::CallClosed { call, outcome, .. } => Some((call.id.clone(), *outcome)),
        _ => None,
    });
    closed.collect()
}

/// The call as it opened, and its body.
pub fn opening(session: &Session, id: &CallId) -> (Call, Value) {
    let mut log = session.log(0, None, None);
    let opened = log.find_map(|(_, fact)| match &fact.event {
        Event::CallOpened { call, body } if &call.id == id => Some((call.clone(), body.clone())),
        _ => None,
    });
    opened.expect("the call opened")
}

pub fn opened_call(session: &Session, id: &CallId) -> Call {
    opening(session, id).0
}

pub fn decision(session: &Session, id: &CallId) -> Decision {
    serde_json::from_value(opening(session, id).1).unwrap()
}

pub fn outcome(session: &Session, id: &CallId) -> Option<Outcome> {
    let closes = closed(&events(session));
    closes
        .into_iter()
        .find(|(call, _)| call == id)
        .map(|(_, outcome)| outcome)
}

/// The log position where `call` opened.
pub fn opened_position(session: &Session, id: &CallId) -> usize {
    let events = events(session);
    let opened = |event: &Event| matches!(event, Event::CallOpened { call, .. } if &call.id == id);
    events.iter().position(opened).expect("the call opened")
}
