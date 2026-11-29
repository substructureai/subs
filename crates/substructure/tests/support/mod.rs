#![allow(dead_code)]

use serde_json::{Value, json};
use substructure::{
    Action, Actor, Branch, Call, CallId, Close, Command, Decision, Error, Event, MemoryStore, Move,
    NewCall, NodeId, Outcome, Refused, Time,
};

pub type Session = Actor<MemoryStore>;

/// A session with a `main` branch, made at position 0.
pub fn session() -> Session {
    let mut session = Actor::open(MemoryStore::default()).unwrap();
    act(&mut session, "main", Action::Move(create("main", None))).unwrap();
    session
}

pub fn apply(session: &mut Session, branch: &str, command: Command) -> Result<Vec<Event>, Refused> {
    match session.apply(Time(0), &branch.into(), command) {
        Ok(events) => Ok(events),
        Err(Error::Refused(refused)) => Err(refused),
        Err(Error::Store(failed)) => panic!("{failed}"),
    }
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
pub fn turn(session: &mut Session, id: &str, branch: &str) -> CallId {
    send(session, call(id, "branch", branch))
}

pub fn branch(session: &Session, name: &str) -> Branch {
    let branch = session.branch(&name.into()).unwrap();
    branch.expect("the branch exists")
}

pub fn deciding(session: &Session, branch: &str) -> CallId {
    let deciding = self::branch(session, branch).deciding;
    deciding.expect("an open decision").id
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

pub fn call(id: &str, kind: &str, branch: &str) -> NewCall {
    NewCall {
        id: id.into(),
        kind: kind.into(),
        branch: branch.into(),
        from: None,
        trace: None,
        body: Value::Null,
        deadline: None,
    }
}

pub fn append(node: &str) -> Action {
    Action::Append {
        node: node.into(),
        body: json!(node),
    }
}

pub fn create(branch: &str, tip: Option<&NodeId>) -> Move {
    Move {
        branch: branch.into(),
        tip: tip.cloned(),
        worker: Some("default".into()),
    }
}

pub fn serving(session: &Session, branch: &str) -> Option<CallId> {
    self::branch(session, branch).serving.map(|call| call.id)
}

pub fn mailbox(session: &Session, branch: &str) -> Vec<CallId> {
    let mailbox = self::branch(session, branch).mailbox;
    mailbox.into_iter().map(|call| call.id).collect()
}

pub fn path(session: &Session, branch: &str) -> Vec<NodeId> {
    let tip = self::branch(session, branch).tip;
    let path = tip.map(|tip| session.path(&tip).unwrap());
    path.unwrap_or_default()
        .into_iter()
        .map(|node| node.id)
        .collect()
}

pub fn events(session: &Session) -> Vec<Event> {
    session.events(0, session.head(), None).unwrap()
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
    let opened = events(session).into_iter().find_map(|event| match event {
        Event::CallOpened { call, body, .. } if &call.id == id => Some((call, body)),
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
    let mut closes = closed(&events(session)).into_iter();
    closes
        .find(|(call, _)| call == id)
        .map(|(_, outcome)| outcome)
}

/// The log position where `call` opened.
pub fn opened_position(session: &Session, id: &CallId) -> usize {
    let events = events(session);
    let opened = |event: &Event| matches!(event, Event::CallOpened { call, .. } if &call.id == id);
    events.iter().position(opened).expect("the call opened")
}

/// A fresh session that `events` are replayed into.
pub fn replayed(events: Vec<Event>) -> Session {
    let mut session = Actor::open(MemoryStore::default()).unwrap();
    session.replay(events).unwrap();
    session
}
