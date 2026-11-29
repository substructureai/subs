mod support;

use serde_json::json;
use substructure::{Action, CallId, Close, Command, Event, Move, NewCall, Outcome, Refused, Time};
use support::*;

#[test]
fn a_call_sent_from_outside_is_the_root_of_its_own_tree() {
    let mut session = session();

    let events = act(
        &mut session,
        "main",
        Action::Send(call("lookup", "tool", "main")),
    )
    .unwrap();

    let lookup = opened_call(&session, &"lookup".into());
    assert_eq!(opened(&events), vec![lookup.id.clone()]);
    assert_eq!(lookup.root, lookup.id);
    assert_eq!((lookup.parent, lookup.cause), (None, None));
    assert_eq!(outcome(&session, &lookup.id), None);
}

#[test]
fn a_call_closes_once_and_later_closes_do_nothing() {
    let mut session = session();
    let lookup = send(&mut session, call("lookup", "tool", "main"));
    let sent = opened_call(&session, &lookup);

    let misaddressed = close(&mut session, "elsewhere", &lookup, Outcome::Ok).unwrap();
    let first = Close {
        body: Some(json!("found")),
        attributes: Some(json!({ "tokens": 12 })),
        ..Close::new(lookup.clone(), Outcome::Ok)
    };
    let first = act(&mut session, "main", Action::Close(first)).unwrap();
    let late = close(&mut session, "main", &lookup, Outcome::Error).unwrap();
    let unknown = close(&mut session, "main", &"ghost".into(), Outcome::Ok).unwrap();

    assert_eq!(
        first,
        vec![Event::CallClosed {
            at: Time(0),
            call: sent,
            outcome: Outcome::Ok,
            body: Some(json!("found")),
            attributes: Some(json!({ "tokens": 12 })),
        }]
    );
    assert!(misaddressed.is_empty() && late.is_empty() && unknown.is_empty());
    assert_eq!(outcome(&session, &lookup), Some(Outcome::Ok));
}

#[test]
fn a_repeated_id_does_nothing() {
    let mut session = session();
    send(&mut session, call("lookup", "tool", "main"));

    let again = NewCall {
        body: json!("different"),
        ..call("lookup", "model", "main")
    };
    let events = act(&mut session, "main", Action::Send(again)).unwrap();

    assert!(events.is_empty());
    assert_eq!(opened_call(&session, &"lookup".into()).kind, "tool");
}

#[test]
fn calls_and_nodes_share_one_id_space_and_slash_is_reserved() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![
            append("question"),
            Action::Call(call("keep", "tool", "main")),
        ],
    )
    .unwrap();
    turn(&mut session, "next", "main");

    let node_named_like_a_call = decide(&mut session, "main", vec![append("keep")]);
    let call_named_like_a_node = act(
        &mut session,
        "main",
        Action::Send(call("question", "tool", "main")),
    );
    let derived_looking = act(
        &mut session,
        "main",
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
    let mut session = session();
    let before = session.clone();

    let refusals = [
        act(
            &mut session,
            "nowhere",
            Action::Send(call("lost", "tool", "nowhere")),
        ),
        act(
            &mut session,
            "fork",
            Action::Move(create("fork", Some(&"ghost".into()))),
        ),
        act(
            &mut session,
            "fork",
            Action::Move(Move {
                worker: None,
                ..create("fork", None)
            }),
        ),
        act(
            &mut session,
            "main",
            Action::Call(call("lost", "tool", "main")),
        ),
        act(&mut session, "main", append("lost")),
        act(
            &mut session,
            "main",
            Action::Send(call("lost", "tool", "fork")),
        ),
        act(
            &mut session,
            "main",
            Action::Send(NewCall {
                from: Some("ghost".into()),
                ..call("lost", "tool", "main")
            }),
        ),
    ];

    assert_eq!(
        refusals.map(Result::unwrap_err),
        [
            Refused::UnknownBranch("nowhere".into()),
            Refused::UnknownNode("ghost".into()),
            Refused::NoWorker("fork".into()),
            Refused::Outside,
            Refused::Outside,
            Refused::Misaddressed("main".into()),
            Refused::Outside,
        ]
    );
    assert_eq!(session, before);
}

#[test]
fn the_host_records_each_delivery_attempt_while_the_call_is_open() {
    let mut session = session();
    let lookup = send(&mut session, call("lookup", "tool", "main"));
    let sent = opened_call(&session, &lookup);
    let dispatched = |attempt| Command::Dispatched {
        call: lookup.clone(),
        attempt,
        executor: "mcp".into(),
    };

    let first = apply(&mut session, "main", dispatched(1)).unwrap();
    close(&mut session, "main", &lookup, Outcome::Cancelled).unwrap();
    let after_close = apply(&mut session, "main", dispatched(2)).unwrap();

    assert_eq!(
        first,
        vec![Event::CallDispatched {
            at: Time(0),
            call: sent,
            attempt: 1,
            executor: "mcp".into()
        }]
    );
    assert!(after_close.is_empty());
}

#[test]
fn timing_out_a_call_cancels_what_it_started_innermost_first_across_branches() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![
            Action::Move(create("helper", None)),
            Action::Call(call("subagent", "branch", "helper")),
        ],
    )
    .unwrap();
    decide(
        &mut session,
        "helper",
        vec![Action::Call(call("grep", "tool", "helper"))],
    )
    .unwrap();
    let later = support::turn(&mut session, "later", "helper");
    let told_of_later = deciding(&session, "helper");

    let events = close(&mut session, "main", &turn, Outcome::TimedOut).unwrap();

    assert_eq!(
        closed(&events),
        vec![
            (CallId::from("grep"), Outcome::Cancelled),
            (told_of_later, Outcome::Cancelled),
            (CallId::from("subagent"), Outcome::Cancelled),
            (turn, Outcome::TimedOut),
        ]
    );
    assert_eq!(serving(&session, "main"), None);
    assert_eq!(serving(&session, "helper"), Some(later));
}

#[test]
fn a_call_never_has_a_later_deadline_than_its_parent() {
    let mut session = session();
    let turn = send(
        &mut session,
        NewCall {
            deadline: Some(Time(100)),
            ..call("turn", "branch", "main")
        },
    );
    let due = |id: &str, deadline: Option<u64>| NewCall {
        deadline: deadline.map(Time),
        ..call(id, "tool", "main")
    };
    let decision = deciding(&session, "main");

    decide(
        &mut session,
        "main",
        vec![
            Action::Call(due("later", Some(500))),
            Action::Call(due("unset", None)),
            Action::Call(due("sooner", Some(50))),
            Action::Send(due("sent", Some(500))),
        ],
    )
    .unwrap();

    let deadline = |id: &CallId| opened_call(&session, id).deadline;
    assert_eq!(deadline(&turn), Some(Time(100)));
    assert_eq!(deadline(&decision), Some(Time(100)));
    assert_eq!(deadline(&CallId::from("later")), Some(Time(100)));
    assert_eq!(deadline(&CallId::from("unset")), Some(Time(100)));
    assert_eq!(deadline(&CallId::from("sooner")), Some(Time(50)));
    assert_eq!(deadline(&CallId::from("sent")), Some(Time(500)));
}
