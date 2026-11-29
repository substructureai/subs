mod support;

use substructure::{Action, CallId, Event, Move, NewCall, NodeId, Outcome, Refused};
use support::*;

#[test]
fn a_decision_grows_its_branch_and_a_move_forks_or_rewinds_one() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let [first, second] = ["first", "second"].map(NodeId::from);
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

    let third = NodeId::from("third");
    assert_eq!(path(&session, "main"), vec![first.clone(), third]);
    assert_eq!(path(&session, "fork"), vec![first, second]);
}

#[test]
fn moving_a_branch_cancels_the_calls_it_made_from_nodes_that_left_its_path() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let [kept, dropped] = ["kept", "dropped"].map(NodeId::from);
    let made_from = |id: &str, node: &substructure::NodeId| {
        Action::Call(NewCall {
            from: Some(node.clone()),
            ..call(id, "tool", "main")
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
        vec![(CallId::from("stale"), Outcome::Cancelled)]
    );
    assert_eq!(outcome(&session, &CallId::from("still needed")), None);
    assert_eq!(path(&session, "main"), vec![kept]);
}

#[test]
fn a_close_appends_nothing_and_the_maker_appends_what_it_wants() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![
            append("question"),
            Action::Call(call("model", "model", "main")),
        ],
    )
    .unwrap();

    let events = close(&mut session, "main", &CallId::from("model"), Outcome::Ok).unwrap();
    decide(&mut session, "main", vec![append("answer")]).unwrap();

    let appended = |event: &Event| matches!(event, Event::NodeAppended { .. });
    assert!(!events.iter().any(appended));
    assert_eq!(
        path(&session, "main"),
        vec![NodeId::from("question"), NodeId::from("answer")]
    );
}

#[test]
fn a_call_is_made_only_from_a_node_on_its_makers_path() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![
            append("kept"),
            Action::Move(create("other", Some(&"kept".into()))),
            append("question"),
            Action::Call(call("other's", "branch", "other")),
        ],
    )
    .unwrap();
    decide(&mut session, "other", vec![append("elsewhere")]).unwrap();
    let made_from = |id: &str, node: &str| NewCall {
        from: Some(node.into()),
        ..call(id, "tool", "main")
    };

    let refusals = ["elsewhere", "ghost"].map(|node| {
        let call = Action::Call(made_from("tool", node));
        decide(&mut session, "main", vec![call])
    });
    let from_outside = act(
        &mut session,
        "main",
        Action::Send(made_from("sent", "question")),
    );
    let on_path =
        ["kept", "question"].map(|node| Action::Call(made_from(&format!("from {node}"), node)));

    assert_eq!(
        refusals.map(Result::unwrap_err),
        [
            Refused::OffPath("elsewhere".into()),
            Refused::OffPath("ghost".into())
        ]
    );
    assert_eq!(from_outside, Err(Refused::OffPath("question".into())));
    let made = decide(&mut session, "main", Vec::from(on_path)).unwrap();
    assert_eq!(
        opened(&made),
        ["from kept", "from question"].map(CallId::from)
    );
}
