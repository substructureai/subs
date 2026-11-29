mod support;

use substructure::{Action, DECIDE, Event, NewCall, Outcome, Store, Time};
use support::*;

/// main runs a turn that calls a subagent on helper, which calls a tool.
fn subagent_at_work() -> Session {
    let mut session = session();
    turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![
            append("question"),
            Action::Move(create("helper", None)),
            Action::Call(call("subagent", "branch", "helper")),
        ],
    )
    .unwrap();
    let tool = NewCall {
        deadline: Some(Time(30)),
        ..call("tool", "tool", "helper")
    };
    decide(
        &mut session,
        "helper",
        vec![append("plan"), Action::Call(tool)],
    )
    .unwrap();
    session
}

#[test]
fn a_branch_reads_its_own_events_and_the_calls_it_made() {
    let session = subagent_at_work();
    let read = |branch: &str| {
        let branch = Some(&branch.into());
        session.store().events(0, session.head(), branch).unwrap()
    };

    let (main, helper) = (read("main"), read("helper"));

    let calls = |events: &[Event]| -> Vec<String> {
        let made = events.iter().filter_map(|event| match event {
            Event::CallOpened { call, .. } if call.kind != DECIDE => Some(call.id.0.clone()),
            _ => None,
        });
        made.collect()
    };
    let nodes = |events: &[Event]| -> Vec<String> {
        let appended = events.iter().filter_map(|event| match event {
            Event::NodeAppended { node, .. } => Some(node.id.0.clone()),
            _ => None,
        });
        appended.collect()
    };
    assert_eq!(calls(&main), ["turn", "subagent"]);
    assert_eq!(calls(&helper), ["subagent", "tool"]);
    assert_eq!(nodes(&main), ["question"]);
    assert_eq!(nodes(&helper), ["plan"]);
}

#[test]
fn the_log_replays_to_the_same_session_and_to_any_past_one() {
    let mut session = subagent_at_work();
    let before_close = events(&session).len();
    let helper = opened_call(&session, &serving(&session, "helper").unwrap());
    let tool = opened(&events(&session)).pop().unwrap();
    close(&mut session, "helper", &tool, Outcome::Ok).unwrap();

    let log = events(&session);
    let past = replayed(log[..before_close].to_vec());

    assert_eq!(replayed(log).store(), session.store());
    assert_eq!(outcome(&past, &tool), None);
    assert_eq!(outcome(&session, &tool), Some(Outcome::Ok));
    assert_eq!(serving(&past, "helper"), Some(helper.id));
}

#[test]
fn the_memory_store_passes_the_store_kit() {
    substructure::check_store(substructure::MemoryStore::default);
}
