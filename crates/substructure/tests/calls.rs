mod support;

use serde_json::json;
use substructure::{Action, CallId, Close, Command, Event, Move, NewCall, Outcome, Refused, Time};
use support::*;

#[test]
fn a_call_sent_from_outside_is_named_by_the_head_and_roots_its_own_tree() {
    let mut session = session();

    let events = act(
        &mut session,
        "main",
        Action::Send(call("lookup", "tool", "main")),
    )
    .unwrap();

    let lookup = opened_call(&session, &"@1/lookup".into());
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

    let first = Close {
        body: Some(json!("found")),
        attributes: Some(json!({ "tokens": 12 })),
        ..Close::new(lookup.clone(), Outcome::Ok)
    };
    let first = act(&mut session, "main", Action::Close(first)).unwrap();
    let late = close(&mut session, "main", &lookup, Outcome::Error).unwrap();

    assert_eq!(
        first,
        vec![Event::CallClosed {
            call: sent,
            outcome: Outcome::Ok,
            body: Some(json!("found")),
            attributes: Some(json!({ "tokens": 12 })),
        }]
    );
    assert!(late.is_empty());
    assert_eq!(outcome(&session, &lookup), Some(Outcome::Ok));
}

#[test]
fn a_worker_names_what_it_makes_and_knows_each_id_in_advance() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let decision = deciding(&session, "main");
    let question = node(&decision, "question");
    let model = NewCall {
        from: Some(question.clone()),
        ..call("model", "model", "main")
    };

    decide(
        &mut session,
        "main",
        vec![append("question"), Action::Call(model)],
    )
    .unwrap();

    let model = opened_call(&session, &id(&decision, "model"));
    assert_eq!(model.from, Some(question.clone()));
    assert_eq!(path(&session, "main"), vec![question]);
}

#[test]
fn a_label_is_non_empty_unique_in_its_command_and_has_no_slash() {
    let mut session = session();
    turn(&mut session, "turn", "main");

    let refusals = [
        decide(&mut session, "main", vec![append("")]),
        decide(&mut session, "main", vec![append("a/b")]),
        decide(
            &mut session,
            "main",
            vec![append("x"), Action::Call(call("x", "tool", "main"))],
        ),
    ];
    let once = decide(&mut session, "main", vec![append("x")]);

    assert_eq!(
        refusals.map(Result::unwrap_err),
        [
            Refused::Label("".into()),
            Refused::Label("a/b".into()),
            Refused::Label("x".into()),
        ]
    );
    assert!(once.is_ok());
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
            Action::Move(create("fork", Some(&"@0/ghost".into()))),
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
    ];

    assert_eq!(
        refusals.map(Result::unwrap_err),
        [
            Refused::UnknownBranch("nowhere".into()),
            Refused::UnknownNode("@0/ghost".into()),
            Refused::NoWorker("fork".into()),
            Refused::Outside,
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
    let main = deciding(&session, "main");
    decide(
        &mut session,
        "main",
        vec![
            Action::Move(create("helper", None)),
            Action::Call(call("subagent", "branch", "helper")),
        ],
    )
    .unwrap();
    let helper = deciding(&session, "helper");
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
            (id(&helper, "grep"), Outcome::Cancelled),
            (told_of_later, Outcome::Cancelled),
            (id(&main, "subagent"), Outcome::Cancelled),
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
    let due = |label: &str, deadline: Option<u64>| NewCall {
        deadline: deadline.map(Time),
        ..call(label, "tool", "main")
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
    assert_eq!(deadline(&id(&decision, "later")), Some(Time(100)));
    assert_eq!(deadline(&id(&decision, "unset")), Some(Time(100)));
    assert_eq!(deadline(&id(&decision, "sooner")), Some(Time(50)));
    assert_eq!(deadline(&id(&decision, "sent")), Some(Time(500)));
}
