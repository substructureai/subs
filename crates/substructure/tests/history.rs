mod support;

use substructure::{Action, CallId, Close, Event, Fork, NewCall, NodeId, Outcome, Refused};
use support::*;

#[test]
fn a_branch_is_appended_to_forked_and_reset() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let [first, second] = ["first", "second"].map(NodeId::from);
    decide(
        &mut session,
        "main",
        vec![
            append("first"),
            append("second"),
            fork("fork", Some(&second)),
            reset("main", Some(&first)),
            append("third"),
        ],
    )
    .unwrap();

    let third = NodeId::from("third");
    assert_eq!(path(&session, "main"), vec![first.clone(), third]);
    assert_eq!(path(&session, "fork"), vec![first, second]);
}

#[test]
fn a_fork_again_does_nothing_but_one_that_differs_is_refused() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let first = NodeId::from("first");
    let forked = vec![append("first"), fork("helper", Some(&first))];
    decide(&mut session, "main", forked).unwrap();

    let again = act(&mut session, "helper", fork("helper", Some(&first)));
    assert_eq!(again, Ok(vec![]));
    let other = Fork {
        branch: "helper".into(),
        tip: Some(first.clone()),
        worker: "other".into(),
    };
    let refused = [fork("helper", None), Action::Fork(other)];
    let refused = refused.map(|fork| act(&mut session, "helper", fork).unwrap_err());
    let exists = Refused::BranchExists("helper".into());
    assert_eq!(refused, [exists.clone(), exists]);
    assert_eq!(path(&session, "helper"), vec![first]);
}

#[test]
fn resetting_a_branch_cancels_the_calls_it_made_from_nodes_that_left_its_path() {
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

    let events = act(&mut session, "main", reset("main", Some(&kept))).unwrap();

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
            fork("other", Some(&"kept".into())),
            append("question"),
            Action::Call(call("other's", "branch", "other")),
        ],
    )
    .unwrap();
    let done = Close::new("other's".into(), Outcome::Ok);
    decide(
        &mut session,
        "other",
        vec![append("elsewhere"), Action::Close(done)],
    )
    .unwrap();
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
