#![allow(dead_code)]

use std::fmt::Debug;

use serde_json::{Value, json};
use substructure::{
    Action, Actor, Branch, Call, CallId, Close, Command, Decision, Error, Event, Fork, MemoryStore,
    NewCall, NodeId, Outcome, Refused, Reset, Store, Time,
};

pub type Session = Actor<MemoryStore>;

/// A session with a `main` branch, made at position 0.
pub fn session() -> Session {
    let mut session = Actor::open(MemoryStore::default()).unwrap();
    act(&mut session, "main", fork("main", None)).unwrap();
    session
}

/// A copy of the session as it is now.
pub fn snapshot(session: &Session) -> Session {
    Actor::open(session.store().clone()).unwrap()
}

pub fn apply<S: Store<Error: Debug>>(
    session: &mut Actor<S>,
    branch: &str,
    command: Command,
) -> Result<Vec<Event>, Refused> {
    match session.apply(Time(0), &branch.into(), command) {
        Ok(events) => Ok(events),
        Err(Error::Refused(refused)) => Err(refused),
        Err(Error::Store(failed)) => panic!("{failed:?}"),
    }
}

pub fn act<S: Store<Error: Debug>>(
    session: &mut Actor<S>,
    branch: &str,
    action: Action,
) -> Result<Vec<Event>, Refused> {
    apply(session, branch, Command::Act(action))
}

/// Sends `new` from outside and returns the id it opened as.
pub fn send<S: Store<Error: Debug>>(session: &mut Actor<S>, new: NewCall) -> CallId {
    let branch = new.branch.0.clone();
    let events = act(session, &branch, Action::Send(new)).unwrap();
    opened(&events)[0].clone()
}

/// Sends a branch call from outside, such as a person's message.
pub fn turn<S: Store<Error: Debug>>(session: &mut Actor<S>, id: &str, branch: &str) -> CallId {
    send(session, call(id, "branch", branch))
}

pub fn branch<S: Store<Error: Debug>>(session: &Actor<S>, name: &str) -> Branch {
    let branch = session.store().branch(&name.into()).unwrap();
    branch.expect("the branch exists")
}

pub fn open_decision<S: Store<Error: Debug>>(session: &Actor<S>, branch: &str) -> CallId {
    let decision = self::branch(session, branch).decision;
    decision.expect("an open decision").id
}

pub fn decide<S: Store<Error: Debug>>(
    session: &mut Actor<S>,
    branch: &str,
    actions: Vec<Action>,
) -> Result<Vec<Event>, Refused> {
    let call = open_decision(session, branch);
    apply(
        session,
        branch,
        Command::Decide {
            call,
            actions,
            state: None,
        },
    )
}

pub fn close<S: Store<Error: Debug>>(
    session: &mut Actor<S>,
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
        ..Default::default()
    }
}

pub fn append(node: &str) -> Action {
    Action::Append {
        node: node.into(),
        body: json!(node),
    }
}

pub fn fork(branch: &str, tip: Option<&NodeId>) -> Action {
    Action::Fork(Fork {
        branch: branch.into(),
        tip: tip.cloned(),
        worker: "default".into(),
    })
}

pub fn reset(branch: &str, tip: Option<&NodeId>) -> Action {
    Action::Reset(Reset {
        branch: branch.into(),
        tip: tip.cloned(),
    })
}

pub fn current<S: Store<Error: Debug>>(session: &Actor<S>, branch: &str) -> Option<CallId> {
    self::branch(session, branch).current.map(|call| call.id)
}

pub fn queue<S: Store<Error: Debug>>(session: &Actor<S>, branch: &str) -> Vec<CallId> {
    let queue = self::branch(session, branch).queue;
    queue.into_iter().map(|call| call.id).collect()
}

pub fn path<S: Store<Error: Debug>>(session: &Actor<S>, branch: &str) -> Vec<NodeId> {
    let tip = self::branch(session, branch).tip;
    let path = tip.map(|tip| session.store().path(&tip).unwrap());
    path.unwrap_or_default()
        .into_iter()
        .map(|node| node.id)
        .collect()
}

pub fn events<S: Store<Error: Debug>>(session: &Actor<S>) -> Vec<Event> {
    session.store().events(0, session.head(), None).unwrap()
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
pub fn opening<S: Store<Error: Debug>>(session: &Actor<S>, id: &CallId) -> (Call, Value) {
    let opened = events(session).into_iter().find_map(|event| match event {
        Event::CallOpened { call, body, .. } if &call.id == id => Some((call, body)),
        _ => None,
    });
    opened.expect("the call opened")
}

pub fn opened_call<S: Store<Error: Debug>>(session: &Actor<S>, id: &CallId) -> Call {
    opening(session, id).0
}

pub fn decision<S: Store<Error: Debug>>(session: &Actor<S>, id: &CallId) -> Decision {
    serde_json::from_value(opening(session, id).1).unwrap()
}

pub fn outcome<S: Store<Error: Debug>>(session: &Actor<S>, id: &CallId) -> Option<Outcome> {
    let mut closes = closed(&events(session)).into_iter();
    closes
        .find(|(call, _)| call == id)
        .map(|(_, outcome)| outcome)
}

/// The log position where `call` opened.
pub fn opened_position<S: Store<Error: Debug>>(session: &Actor<S>, id: &CallId) -> usize {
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
