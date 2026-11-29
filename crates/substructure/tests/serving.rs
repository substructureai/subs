mod support;

use serde_json::json;
use substructure::{
    Action, CallId, Close, DECIDE, Decision, Event, Move, NewCall, Outcome, Refused,
};
use support::*;

#[test]
fn an_idle_branch_serves_a_call_by_deciding_under_it() {
    let mut session = session();

    let turn = send(&mut session, call("turn", "branch", "main"));

    let decision = opened_call(&session, &deciding(&session, "main"));
    assert_eq!(
        opened(&events(&session)),
        vec![turn.clone(), decision.id.clone()]
    );
    assert_eq!(decision.id, "975835de1c9756ce".into());
    assert_eq!(decision.kind, DECIDE);
    assert_eq!(decision.parent, Some(turn.clone()));
    assert_eq!(decision.root, turn);
    assert_eq!(
        support::decision(&session, &decision.id),
        Decision {
            branch: "main".into(),
            serving: turn.clone(),
            since: 0,
            until: 2,
        }
    );
    assert_eq!(serving(&session, "main"), Some(turn));
}

#[test]
fn a_branch_ends_its_call_with_a_close_or_when_nothing_under_it_is_open() {
    let mut session = session();
    let closed_by_worker = turn(&mut session, "closed", "main");
    let close = Close {
        body: Some(json!("done")),
        ..Close::new(closed_by_worker.clone(), Outcome::Ok)
    };
    decide(&mut session, "main", vec![Action::Close(close)]).unwrap();

    let quiet = turn(&mut session, "quiet", "main");
    let events = decide(&mut session, "main", vec![append("note")]).unwrap();

    assert_eq!(outcome(&session, &closed_by_worker), Some(Outcome::Ok));
    assert_eq!(closed(&events).last(), Some(&(quiet, Outcome::Ok)));
    assert_eq!(serving(&session, "main"), None);
}

#[test]
fn a_branch_decides_again_when_a_call_it_made_closes() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    let first = deciding(&session, "main");
    decide(
        &mut session,
        "main",
        vec![Action::Call(call("model", "model", "main"))],
    )
    .unwrap();
    let model = CallId::from("model");

    close(&mut session, "main", &model, Outcome::Ok).unwrap();

    let second = deciding(&session, "main");
    let decision = support::decision(&session, &second);
    assert_eq!(opened_call(&session, &second).parent, Some(turn.clone()));
    assert_eq!(decision.since, opened_position(&session, &first));
    assert_eq!(decision.until, opened_position(&session, &second));
    let new = &events(&session)[decision.since..decision.until];
    assert_eq!(closed(new).last(), Some(&(model, Outcome::Ok)));
    assert_eq!(outcome(&session, &turn), None);
}

#[test]
fn a_failed_decision_fails_the_call_it_serves_and_an_ok_close_decides_nothing() {
    let mut session = session();
    let failed = turn(&mut session, "failed", "main");
    let next = turn(&mut session, "next", "main");
    let decision = deciding(&session, "main");

    close(&mut session, "main", &decision, Outcome::TimedOut).unwrap();
    let decision = deciding(&session, "main");
    close(&mut session, "main", &decision, Outcome::Ok).unwrap();

    assert_eq!(outcome(&session, &failed), Some(Outcome::TimedOut));
    assert_eq!(outcome(&session, &next), Some(Outcome::Ok));
}

#[test]
fn calls_that_arrive_while_a_branch_is_busy_are_served_first_in_first_out() {
    let mut session = session();
    let first = turn(&mut session, "first", "main");
    let second = turn(&mut session, "second", "main");
    let third = turn(&mut session, "third", "main");
    assert_eq!(
        mailbox(&session, "main"),
        vec![second.clone(), third.clone()]
    );

    decide(&mut session, "main", vec![]).unwrap();
    decide(&mut session, "main", vec![]).unwrap();

    assert_eq!(outcome(&session, &first), Some(Outcome::Ok));
    assert_eq!(serving(&session, "main"), Some(second));
    assert_eq!(mailbox(&session, "main"), vec![third]);
}

#[test]
fn a_call_arriving_mid_decision_is_decided_on_once_the_open_decision_closes() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    let first = deciding(&session, "main");

    let arrival = act(
        &mut session,
        "main",
        Action::Send(call("message", "branch", "main")),
    )
    .unwrap();
    assert_eq!(opened(&arrival).len(), 1);

    let events = decide(&mut session, "main", vec![]).unwrap();
    let second = deciding(&session, "main");
    assert_ne!(first, second);
    assert_eq!(opened(&events), vec![second]);
    assert_eq!(outcome(&session, &turn), None);
}

#[test]
fn a_worker_refuses_merges_or_cancels_waiting_calls() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    let [refused, merged, cancelled] =
        ["refused", "merged", "cancelled"].map(|id| support::turn(&mut session, id, "main"));
    decide(&mut session, "main", vec![]).unwrap();

    let refuse = Close {
        body: Some(json!("busy")),
        ..Close::new(refused.clone(), Outcome::Error)
    };
    decide(
        &mut session,
        "main",
        vec![
            Action::Close(refuse),
            append("merged message"),
            Action::Close(Close::new(merged.clone(), Outcome::Ok)),
            Action::Close(Close::new(cancelled.clone(), Outcome::Cancelled)),
        ],
    )
    .unwrap();

    assert_eq!(outcome(&session, &refused), Some(Outcome::Error));
    assert_eq!(outcome(&session, &merged), Some(Outcome::Ok));
    assert_eq!(outcome(&session, &cancelled), Some(Outcome::Cancelled));
    assert!(mailbox(&session, "main").is_empty());
    assert_eq!(outcome(&session, &turn), Some(Outcome::Ok));
}

#[test]
fn a_worker_is_not_asked_again_about_what_it_closed_itself() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![
            append("question"),
            Action::Call(call("a", "tool", "main")),
            Action::Call(call("b", "tool", "main")),
            Action::Call(NewCall {
                from: Some("question".into()),
                ..call("c", "tool", "main")
            }),
        ],
    )
    .unwrap();
    close(&mut session, "main", &"a".into(), Outcome::Ok).unwrap();
    let rewind = Move {
        branch: "main".into(),
        tip: None,
        worker: None,
    };

    let events = decide(
        &mut session,
        "main",
        vec![
            Action::Close(Close::new("b".into(), Outcome::Cancelled)),
            Action::Move(rewind),
        ],
    )
    .unwrap();

    assert!(opened(&events).is_empty());
    assert_eq!(
        closed(&events)[1..],
        [
            ("b".into(), Outcome::Cancelled),
            ("c".into(), Outcome::Cancelled),
            (turn, Outcome::Ok),
        ]
    );
}

#[test]
fn a_sent_call_starts_its_own_tree_and_tells_no_one_when_it_closes() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![Action::Send(call("detached", "tool", "main"))],
    )
    .unwrap();
    assert_eq!(outcome(&session, &turn), Some(Outcome::Ok));
    let detached = CallId::from("detached");

    let events = close(&mut session, "main", &detached, Outcome::Ok).unwrap();

    let sent = opened_call(&session, &detached);
    assert_eq!(sent.cause, Some(turn));
    assert_eq!((sent.parent, sent.root), (None, detached.clone()));
    assert_eq!(closed(&events), vec![(detached, Outcome::Ok)]);
}

#[test]
fn a_refused_decision_applies_none_of_its_actions() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let before = session.store().clone();

    let refused = decide(
        &mut session,
        "main",
        vec![
            append("note"),
            Action::Call(call("lost", "branch", "nowhere")),
        ],
    );
    let opens_a_decision = decide(
        &mut session,
        "main",
        vec![Action::Call(call("decide", DECIDE, "main"))],
    );
    let turn = serving(&session, "main").unwrap();
    let after_closing_what_it_serves = decide(
        &mut session,
        "main",
        vec![
            Action::Close(Close::new(turn, Outcome::Ok)),
            Action::Call(call("orphan", "tool", "main")),
        ],
    );
    let works_elsewhere = decide(
        &mut session,
        "main",
        vec![
            Action::Move(create("helper", None)),
            Action::Send(call("tool", "tool", "helper")),
        ],
    );

    assert_eq!(refused, Err(Refused::UnknownBranch("nowhere".into())));
    assert_eq!(opens_a_decision, Err(Refused::OpensDecision));
    assert_eq!(
        after_closing_what_it_serves,
        Err(Refused::NotServing("orphan".into()))
    );
    assert_eq!(works_elsewhere, Err(Refused::WorksElsewhere("tool".into())));
    assert_eq!(session.store(), &before);
}

#[test]
fn a_decision_applies_once() {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let decision = deciding(&session, "main");
    let decide_again = || substructure::Command::Decide {
        call: decision.clone(),
        actions: vec![append("note")],
    };

    let first = apply(&mut session, "main", decide_again()).unwrap();
    let retried = apply(&mut session, "main", decide_again()).unwrap();

    let appended = |events: &[Event]| {
        let appended = events
            .iter()
            .filter(|event| matches!(event, Event::NodeAppended { .. }));
        appended.count()
    };
    assert_eq!(appended(&first), 1);
    assert!(retried.is_empty());
}

#[test]
fn no_branch_waits_on_itself_however_indirectly() {
    let mut session = session();
    act(&mut session, "helper", Action::Move(create("helper", None))).unwrap();
    turn(&mut session, "turn", "main");
    turn(&mut session, "job", "helper");
    let waits = |id: &str, on: &str| vec![Action::Call(call(id, "branch", on))];

    let on_itself = decide(&mut session, "main", waits("self", "main"));
    decide(&mut session, "helper", waits("asks main", "main")).unwrap();
    let back = decide(&mut session, "main", waits("asks helper", "helper"));
    let sent = decide(
        &mut session,
        "main",
        vec![Action::Send(call("later", "branch", "main"))],
    );

    assert_eq!(on_itself, Err(Refused::Cycle("self".into())));
    assert_eq!(back, Err(Refused::Cycle("asks helper".into())));
    assert!(sent.is_ok());
    assert_eq!(
        mailbox(&session, "main"),
        ["asks main", "later"].map(CallId::from)
    );
}
