#![allow(dead_code)]

use serde_json::Value;
use substructure::{
    Actor, BranchName, CallId, Command, Event, Move, NewCall, Outcome, Refused, Reply, Time,
};

pub fn actor() -> Actor {
    let mut actor = Actor::default();
    apply(&mut actor, create("main", None)).unwrap();
    actor
}

pub fn apply(actor: &mut Actor, command: Command) -> Result<Vec<Event>, Refused> {
    let facts = actor.apply(Time(0), command)?;
    Ok(facts.iter().map(|fact| fact.event.clone()).collect())
}

pub fn create(branch: &str, tip: Option<&str>) -> Command {
    Command::Move(Move {
        branch: branch.into(),
        tip: tip.map(Into::into),
        worker: Some("default".into()),
    })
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
