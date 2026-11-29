mod support;

use substructure::{Action, Actor, Event, NewCall, Outcome, Time};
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
    let read = |branch: &str| -> Vec<Event> {
        let branch = branch.into();
        let log = session.log(0, None, Some(&branch));
        log.map(|(_, fact)| fact.event.clone()).collect()
    };

    let (main, helper) = (read("main"), read("helper"));

    let calls = |events: &[Event]| -> Vec<String> {
        let opened = opened(events).into_iter();
        let labels =
            opened.filter_map(|id| id.0.split_once('/').map(|(_, label)| label.to_owned()));
        labels.collect()
    };
    let nodes = |events: &[Event]| -> Vec<String> {
        let appended = events.iter().filter_map(|event| match event {
            Event::NodeAppended { node, .. } => {
                Some(node.id.0.split_once('/').unwrap().1.to_owned())
            }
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

    let log = session.log(0, None, None).map(|(_, fact)| fact.clone());
    let replayed = Actor::replay(log);
    let past = session.at(before_close);

    assert_eq!(replayed, session);
    assert_eq!(outcome(&past, &tool), None);
    assert_eq!(outcome(&session, &tool), Some(Outcome::Ok));
    assert_eq!(serving(&past, "helper"), Some(helper.id));
}
