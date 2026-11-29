mod support;

use serde_json::json;
use substructure::{Action, CallId, Close, Command, Event, NewCall, Outcome, Refused, Time};
use support::*;

#[test]
fn a_call_sent_from_outside_is_the_root_of_its_own_tree() {
    let mut actor = actor();

    let events = act(&mut actor, Action::Send(call("c1", "tool", "main"))).unwrap();

    let opened = actor.call(&CallId::from("c1")).unwrap();
    assert_eq!(
        events,
        vec![Event::CallOpened {
            call: opened.clone()
        }]
    );
    assert_eq!(opened.root, CallId::from("c1"));
    assert_eq!((opened.parent.clone(), opened.cause.clone()), (None, None));
    assert_eq!(outcome(&actor, "c1"), None);
}

#[test]
fn a_call_closes_once_and_later_replies_do_nothing() {
    let mut actor = actor();
    act(&mut actor, Action::Send(call("c1", "tool", "main"))).unwrap();

    let first = act(
        &mut actor,
        Action::Close(close("c1", Outcome::Ok, json!(1))),
    )
    .unwrap();
    let late = act(
        &mut actor,
        Action::Close(close("c1", Outcome::Error, json!(2))),
    )
    .unwrap();
    let cancel = act(
        &mut actor,
        Action::Close(Close::new("c1".into(), Outcome::Cancelled)),
    )
    .unwrap();

    assert_eq!(closed(&first), vec![("c1".into(), Outcome::Ok)]);
    assert!(late.is_empty() && cancel.is_empty());
    assert_eq!(outcome(&actor, "c1"), Some(Outcome::Ok));
}

#[test]
fn a_repeated_id_does_nothing() {
    let mut actor = actor();
    act(&mut actor, Action::Send(call("c1", "tool", "main"))).unwrap();

    let mut again = call("c1", "model", "main");
    again.body = json!("different");
    let events = act(&mut actor, Action::Send(again)).unwrap();

    assert!(events.is_empty());
    assert_eq!(actor.call(&CallId::from("c1")).unwrap().kind, "tool");
}

#[test]
fn calls_and_nodes_share_one_id_space_and_slash_is_reserved() {
    let mut actor = actor();
    send_turn(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            append("question"),
            Action::Call(call("keep", "tool", "main")),
        ],
    )
    .unwrap();
    send_turn(&mut actor, "next", "main").unwrap();

    let node_named_like_a_call = decide(&mut actor, "main", vec![append("keep")]);
    let call_named_like_a_node = act(&mut actor, Action::Send(call("question", "tool", "main")));
    let derived_looking = act(
        &mut actor,
        Action::Send(call("turn/decide@3", "tool", "main")),
    );

    assert_eq!(node_named_like_a_call, Err(Refused::Taken("keep".into())));
    assert_eq!(
        call_named_like_a_node,
        Err(Refused::Taken("question".into()))
    );
    assert_eq!(
        derived_looking,
        Err(Refused::Reserved("turn/decide@3".into()))
    );
}

#[test]
fn a_refused_command_writes_nothing() {
    let mut actor = actor();
    let before = actor.clone();

    let refusals = [
        act(&mut actor, Action::Send(call("c1", "tool", "nowhere"))),
        act(
            &mut actor,
            Action::Close(close("ghost", Outcome::Ok, json!(1))),
        ),
        act(&mut actor, Action::Move(create("fork", Some("ghost")))),
        act(&mut actor, Action::Call(call("c2", "tool", "main"))),
        act(&mut actor, append("n1")),
    ];

    assert_eq!(
        refusals.map(Result::unwrap_err),
        [
            Refused::UnknownBranch("nowhere".into()),
            Refused::UnknownCall("ghost".into()),
            Refused::UnknownNode("ghost".into()),
            Refused::Outside,
            Refused::Outside,
        ]
    );
    assert_eq!(actor, before);
}

#[test]
fn the_host_records_each_delivery_attempt_while_the_call_is_open() {
    let mut actor = actor();
    act(&mut actor, Action::Send(call("c1", "tool", "main"))).unwrap();
    let dispatched = |attempt| Command::Dispatched {
        call: "c1".into(),
        attempt,
        executor: "mcp".into(),
    };

    let first = apply(&mut actor, dispatched(1)).unwrap();
    act(
        &mut actor,
        Action::Close(Close::new("c1".into(), Outcome::Cancelled)),
    )
    .unwrap();
    let after_close = apply(&mut actor, dispatched(2)).unwrap();

    assert_eq!(
        first,
        vec![Event::CallDispatched {
            call: "c1".into(),
            attempt: 1,
            executor: "mcp".into()
        }]
    );
    assert!(after_close.is_empty());
}

#[test]
fn closing_a_call_cancels_what_it_started_innermost_first() {
    let mut actor = actor();
    send_turn(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            Action::Move(create("helper", None)),
            Action::Call(call("subagent", "branch", "helper")),
        ],
    )
    .unwrap();
    decide(
        &mut actor,
        "helper",
        vec![Action::Call(call("grep", "tool", "helper"))],
    )
    .unwrap();
    send_turn(&mut actor, "later", "helper").unwrap();
    let told_of_later = deciding(&actor, "helper").0;

    let events = act(
        &mut actor,
        Action::Close(Close::new("turn".into(), Outcome::Cancelled)),
    )
    .unwrap();

    assert_eq!(
        closed(&events),
        vec![
            ("grep".into(), Outcome::Cancelled),
            (told_of_later, Outcome::Cancelled),
            ("subagent".into(), Outcome::Cancelled),
            ("turn".into(), Outcome::Cancelled),
        ]
    );
    assert_eq!(actor.branch(&name("main")).unwrap().serving, None);
    assert_eq!(
        actor.branch(&name("helper")).unwrap().serving,
        Some("later".into())
    );
}

#[test]
fn a_call_never_has_a_later_deadline_than_its_parent() {
    let mut actor = actor();
    let turn = NewCall {
        deadline: Some(Time(100)),
        ..call("turn", "branch", "main")
    };
    act(&mut actor, Action::Send(turn)).unwrap();
    let due = |id: &str, deadline: Option<u64>| NewCall {
        deadline: deadline.map(Time),
        ..call(id, "tool", "main")
    };
    let decision = deciding(&actor, "main");

    decide(
        &mut actor,
        "main",
        vec![
            Action::Call(due("later", Some(500))),
            Action::Call(due("unset", None)),
            Action::Call(due("sooner", Some(50))),
            Action::Send(due("sent", Some(500))),
        ],
    )
    .unwrap();

    let deadline = |id: &str| actor.call(&CallId::from(id)).unwrap().deadline;
    assert_eq!(deadline(&decision.0), Some(Time(100)));
    assert_eq!(deadline("later"), Some(Time(100)));
    assert_eq!(deadline("unset"), Some(Time(100)));
    assert_eq!(deadline("sooner"), Some(Time(50)));
    assert_eq!(deadline("sent"), Some(Time(500)));
}

#[test]
fn the_host_times_out_a_call_and_everything_under_it_is_cancelled() {
    let mut actor = actor();
    send_turn(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![Action::Call(call("slow", "tool", "main"))],
    )
    .unwrap();

    let timed_out = Close::new("turn".into(), Outcome::TimedOut);
    let events = act(&mut actor, Action::Close(timed_out)).unwrap();

    assert_eq!(
        closed(&events),
        vec![
            ("slow".into(), Outcome::Cancelled),
            ("turn".into(), Outcome::TimedOut),
        ]
    );
}
