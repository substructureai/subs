mod support;

use substructure::{Action, Event, Move, NewCall, Outcome, Refused};
use support::*;

#[test]
fn a_decision_grows_its_branch_and_a_move_forks_or_rewinds_one() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let decision = deciding(&session, "main");
    let [first, second] = ["first", "second"].map(|label| node(&decision, label));
    let rewind = Move {
        branch: "main".into(),
        tip: Some(first.clone()),
        worker: None,
    };

    decide(
        &mut session,
        "main",
        vec![
            append("first"),
            append("second"),
            Action::Move(create("fork", Some(&second))),
            Action::Move(rewind),
            append("third"),
        ],
    )
    .unwrap();

    let third = node(&decision, "third");
    assert_eq!(path(&session, "main"), vec![first.clone(), third]);
    assert_eq!(path(&session, "fork"), vec![first, second]);
}

#[test]
fn moving_a_branch_cancels_the_calls_it_made_from_nodes_that_left_its_path() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let decision = deciding(&session, "main");
    let [kept, dropped] = ["kept", "dropped"].map(|label| node(&decision, label));
    let made_from = |label: &str, node: &substructure::NodeId| {
        Action::Call(NewCall {
            from: Some(node.clone()),
            ..call(label, "tool", "main")
        })
    };
    decide(
        &mut session,
        "main",
        vec![
            append("kept"),
            append("dropped"),
            made_from("still needed", &kept),
            made_from("stale", &dropped),
        ],
    )
    .unwrap();

    let rewind = Move {
        branch: "main".into(),
        tip: Some(kept.clone()),
        worker: None,
    };
    let events = act(&mut session, "main", Action::Move(rewind)).unwrap();

    assert_eq!(
        closed(&events),
        vec![(id(&decision, "stale"), Outcome::Cancelled)]
    );
    assert_eq!(outcome(&session, &id(&decision, "still needed")), None);
    assert_eq!(path(&session, "main"), vec![kept]);
}

#[test]
fn a_close_appends_nothing_and_the_maker_appends_what_it_wants() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let first = deciding(&session, "main");
    decide(
        &mut session,
        "main",
        vec![
            append("question"),
            Action::Call(call("model", "model", "main")),
        ],
    )
    .unwrap();

    let events = close(&mut session, "main", &id(&first, "model"), Outcome::Ok).unwrap();
    let second = deciding(&session, "main");
    decide(&mut session, "main", vec![append("answer")]).unwrap();

    let appended = |event: &Event| matches!(event, Event::NodeAppended { .. });
    assert!(!events.iter().any(appended));
    assert_eq!(
        path(&session, "main"),
        vec![node(&first, "question"), node(&second, "answer")]
    );
}

#[test]
fn a_call_is_made_only_from_its_makers_path() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![
            Action::Move(create("other", None)),
            Action::Call(call("other's", "branch", "other")),
        ],
    )
    .unwrap();
    let elsewhere = deciding(&session, "other");
    decide(&mut session, "other", vec![append("elsewhere")]).unwrap();

    let made_from = |label: &str| NewCall {
        from: Some(node(&elsewhere, "elsewhere")),
        ..call(label, "tool", "main")
    };
    let off_path = decide(&mut session, "main", vec![Action::Call(made_from("tool"))]);
    let from_outside = act(&mut session, "main", Action::Send(made_from("sent")));

    assert!(matches!(off_path, Err(Refused::OffPath { .. })));
    assert_eq!(from_outside, Err(Refused::Outside));
}
