#![allow(dead_code)]

use serde_json::{Value, json};
use substructure::{
    Action, Actor, BranchName, CallId, Command, Config, Event, Move, NewCall, Outcome, Refused,
    Reply, Time,
};

pub fn config() -> Config {
    Config {
        guarded: ["model".into()].into(),
    }
}

pub fn actor() -> Actor {
    let mut actor = Actor::new(config());
    act(&mut actor, Action::Move(create("main", None))).unwrap();
    actor
}

pub fn apply(actor: &mut Actor, command: Command) -> Result<Vec<Event>, Refused> {
    let facts = actor.apply(Time(0), command)?;
    Ok(facts.iter().map(|fact| fact.event.clone()).collect())
}

pub fn act(actor: &mut Actor, action: Action) -> Result<Vec<Event>, Refused> {
    apply(actor, Command::Act(action))
}

pub fn create(branch: &str, tip: Option<&str>) -> Move {
    Move {
        branch: branch.into(),
        tip: tip.map(Into::into),
        worker: Some("default".into()),
    }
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

pub fn reply(call: &str, outcome: Outcome, body: Value) -> Reply {
    Reply {
        call: call.into(),
        outcome,
        body: Some(body),
        usage: None,
    }
}

pub fn outcome(actor: &Actor, call: &str) -> Option<Outcome> {
    actor.outcome(&CallId::from(call))
}

pub fn closed(events: &[Event]) -> Vec<(String, Outcome)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::CallClosed { call, outcome, .. } => Some((call.0.clone(), *outcome)),
            _ => None,
        })
        .collect()
}

pub fn name(branch: &str) -> BranchName {
    branch.into()
}

pub fn send_turn(actor: &mut Actor, id: &str, branch: &str) -> Result<Vec<Event>, Refused> {
    apply(
        actor,
        Command::Act(Action::Send(call(id, "branch", branch))),
    )
}

pub fn deciding(actor: &Actor, branch: &str) -> CallId {
    let branch = actor.branch(&name(branch)).expect("the branch exists");
    branch.deciding.clone().expect("an open decision")
}

pub fn decide(
    actor: &mut Actor,
    branch: &str,
    actions: Vec<Action>,
) -> Result<Vec<Event>, Refused> {
    let call = deciding(actor, branch);
    apply(actor, Command::Decide { call, actions })
}

pub fn append(node: &str) -> Action {
    Action::Append {
        node: node.into(),
        body: json!(node),
        answers: None,
    }
}

pub fn opened(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::CallOpened { call } => Some(call.id.0.clone()),
            _ => None,
        })
        .collect()
}

/// The log position where `call` opened.
pub fn opened_at(actor: &Actor, call: &CallId) -> usize {
    let mut log = actor.log(0, None, None);
    let opened =
        log.find(|(_, fact)| matches!(&fact.event, Event::CallOpened { call: c } if &c.id == call));
    opened.expect("the call opened").0
}
