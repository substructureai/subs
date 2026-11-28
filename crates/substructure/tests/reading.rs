mod support;

use serde_json::json;
use substructure::{Action, Actor, Event, NewCall, Outcome, Time};
use support::*;

/// main runs a turn that calls a subagent on helper, which calls a tool.
fn subagent_at_work() -> Actor {
    let mut actor = actor();
    send_turn(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            append("question"),
            Action::Move(create("helper", Some("question"))),
            Action::Call(call("subagent", "branch", "helper")),
        ],
    )
    .unwrap();
    let tool = NewCall {
        deadline: Some(Time(30)),
        ..call("tool", "tool", "helper")
    };
    decide(
        &mut actor,
        "helper",
        vec![append("plan"), Action::Call(tool)],
    )
    .unwrap();
    actor
}

#[test]
fn a_branch_reads_its_own_facts_and_the_calls_it_made() {
    let actor = subagent_at_work();
    let read = |branch: &str| -> Vec<Event> {
        let branch = name(branch);
        let facts = actor.log(0, None, Some(&branch));
        facts.map(|(_, fact)| fact.event.clone()).collect()
    };

    let (main, helper) = (read("main"), read("helper"));

    let has_call = |events: &[Event], id: &str| opened(events).contains(&id.to_string());
    let has_node = |events: &[Event], id: &str| {
        let appended =
            |event: &Event| matches!(event, Event::NodeAppended { node, .. } if node.id.0 == id);
        events.iter().any(appended)
    };
    assert!(has_call(&main, "turn") && has_call(&main, "subagent") && !has_call(&main, "tool"));
    assert!(
        has_call(&helper, "subagent") && has_call(&helper, "tool") && !has_call(&helper, "turn")
    );
    assert!(has_node(&main, "question") && !has_node(&main, "plan"));
    assert!(has_node(&helper, "plan") && !has_node(&helper, "question"));
}

#[test]
fn a_host_finds_every_open_call_and_each_branchs_oldest_first() {
    let mut actor = subagent_at_work();
    send_turn(&mut actor, "waiting", "helper").unwrap();

    let everywhere: Vec<_> = actor.open_calls().map(|call| call.id.0.clone()).collect();
    let branches: Vec<_> = actor.branches().map(|(name, _)| name.0.clone()).collect();

    let open: Vec<_> = actor
        .open(&name("helper"))
        .iter()
        .map(|call| (call.id.0.clone(), call.deadline))
        .collect();

    assert_eq!(
        open,
        vec![
            ("subagent".into(), None),
            ("tool".into(), Some(Time(30))),
            ("waiting".into(), None),
            (deciding(&actor, "helper").0, None),
        ]
    );
    assert_eq!(
        actor.branch(&name("helper")).unwrap().mailbox,
        vec!["waiting".into()]
    );
    assert_eq!(everywhere[..3], ["turn", "subagent", "tool"]);
    assert_eq!(everywhere.len(), 5);
    assert_eq!(branches, ["helper", "main"]);
}

#[test]
fn the_log_replays_to_the_same_actor_and_reads_the_past_as_it_was() {
    let mut actor = subagent_at_work();
    let before_reply = actor.log(0, None, None).count();
    act(
        &mut actor,
        Action::Reply(reply("tool", Outcome::Ok, json!("done"))),
    )
    .unwrap();

    let log = actor.log(0, None, None).map(|(_, fact)| fact.clone());
    let replayed = Actor::replay(config(), log);
    let past = actor.at(before_reply);

    assert_eq!(replayed, actor);
    assert_eq!(outcome(&past, "tool"), None);
    assert_eq!(outcome(&actor, "tool"), Some(Outcome::Ok));
    let open_then: Vec<_> = past
        .open(&name("helper"))
        .iter()
        .map(|call| call.id.0.clone())
        .collect();
    assert_eq!(open_then, ["subagent", "tool"]);
}
