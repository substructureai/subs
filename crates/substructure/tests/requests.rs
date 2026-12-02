mod support;

use serde_json::json;
use substructure::{
    Action, CallId, Close, Command, DECIDE, Decision, Event, NewCall, Outcome, Refused,
};
use support::*;

#[test]
fn an_idle_branch_starts_a_request_by_opening_a_decision_under_it() {
    let mut session = session();

    let turn = send(&mut session, call("turn", "branch", "main"));

    let decision = opened_call(&session, &open_decision(&session, "main"));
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
            current: turn.clone(),
            since: 0,
            until: 2,
        }
    );
    assert_eq!(current(&session, "main"), Some(turn));
}

#[test]
fn a_decision_opens_under_another_id_when_a_caller_took_its_own() {
    let mut session = session();
    let mut other = snapshot(&session);
    send(&mut other, call("lookup", "tool", "main"));
    send(&mut other, call("turn", "branch", "main"));
    let taken = open_decision(&other, "main");

    send(&mut session, call(&taken.0, "tool", "main"));
    send(&mut session, call("turn", "branch", "main"));

    let decision = open_decision(&session, "main");
    assert_ne!(decision, taken);
    assert_eq!(opened_position(&session, &decision), 3);
}

#[test]
fn the_current_request_stays_open_until_the_worker_closes_it() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    decide(&mut session, "main", vec![append("note")]).unwrap();
    let waiting = branch(&session, "main");

    let message = support::turn(&mut session, "message", "main");
    let close = Close {
        body: Some(json!("done")),
        ..Close::new(turn.clone(), Outcome::Ok)
    };
    decide(&mut session, "main", vec![Action::Close(close)]).unwrap();

    assert_eq!(waiting.current.map(|call| call.id), Some(turn.clone()));
    assert_eq!(waiting.decision, None);
    assert_eq!(outcome(&session, &turn), Some(Outcome::Ok));
    assert_eq!(current(&session, "main"), Some(message));
}

#[test]
fn a_branch_decides_again_when_a_call_it_made_closes() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    let first = open_decision(&session, "main");
    decide(
        &mut session,
        "main",
        vec![Action::Call(call("model", "model", "main"))],
    )
    .unwrap();
    let model = CallId::from("model");

    close(&mut session, "main", &model, Outcome::Ok).unwrap();

    let second = open_decision(&session, "main");
    let decision = support::decision(&session, &second);
    assert_eq!(opened_call(&session, &second).parent, Some(turn.clone()));
    assert_eq!(decision.since, opened_position(&session, &first));
    assert_eq!(decision.until, opened_position(&session, &second));
    let new = &events(&session)[decision.since..decision.until];
    assert_eq!(closed(new).last(), Some(&(model, Outcome::Ok)));
    assert_eq!(outcome(&session, &turn), None);
}

/// `main` working on a turn, decided once with a state and asked to
/// decide again.
fn decided_with_state() -> (Session, CallId) {
    let mut session = session();
    turn(&mut session, "turn", "main");
    let first = open_decision(&session, "main");
    let decide = Command::Decide {
        call: first.clone(),
        actions: vec![Action::Call(call("model", "model", "main"))],
        state: Some(json!({"model": "small"})),
    };
    apply(&mut session, "main", decide).unwrap();
    close(&mut session, "main", &"model".into(), Outcome::Ok).unwrap();
    (session, first)
}

#[test]
fn a_decisions_state_closes_it_and_becomes_the_branchs_state() {
    let (session, first) = decided_with_state();

    let state = events(&session).into_iter().find_map(|event| match event {
        Event::CallClosed { call, body, .. } if call.id == first => body,
        _ => None,
    });
    assert_eq!(state, Some(json!({"model": "small"})));
    assert_eq!(branch(&session, "main").state, state);
    let replayed = replayed(events(&session));
    assert_eq!(branch(&replayed, "main").state, state);
}

#[test]
fn a_decision_that_fails_or_is_closed_from_outside_keeps_the_branchs_state() {
    for outcome in [Outcome::Error, Outcome::Ok] {
        let (mut session, _) = decided_with_state();
        let second = open_decision(&session, "main");
        let forged = Close {
            body: Some(json!({"model": "forged"})),
            ..Close::new(second, outcome)
        };

        act(&mut session, "main", Action::Close(forged)).unwrap();

        let state = branch(&session, "main").state;
        assert_eq!(state, Some(json!({"model": "small"})), "{outcome:?}");
    }
}

#[test]
fn a_failed_decision_fails_the_current_request_and_an_ok_close_decides_nothing() {
    let mut session = session();
    let failed = turn(&mut session, "failed", "main");
    let next = turn(&mut session, "next", "main");
    let decision = open_decision(&session, "main");

    let why = Close {
        body: Some(json!("no agent is named main")),
        ..Close::new(decision, Outcome::TimedOut)
    };
    let events = act(&mut session, "main", Action::Close(why)).unwrap();
    let decision = open_decision(&session, "main");
    close(&mut session, "main", &decision, Outcome::Ok).unwrap();

    let told = events.iter().find_map(|event| match event {
        Event::CallClosed { call, body, .. } if call.id == failed => body.clone(),
        _ => None,
    });
    assert_eq!(told, Some(json!("no agent is named main")));
    assert_eq!(outcome(&session, &failed), Some(Outcome::TimedOut));
    assert_eq!(outcome(&session, &next), None);
    assert_eq!(branch(&session, "main").decision, None);
}

#[test]
fn requests_that_arrive_while_a_branch_is_busy_are_taken_oldest_first() {
    let mut session = session();
    let first = turn(&mut session, "first", "main");
    let second = turn(&mut session, "second", "main");
    let third = turn(&mut session, "third", "main");
    assert_eq!(queue(&session, "main"), vec![second.clone(), third.clone()]);

    let done = Close::new(first.clone(), Outcome::Ok);
    decide(&mut session, "main", vec![Action::Close(done)]).unwrap();

    assert_eq!(outcome(&session, &first), Some(Outcome::Ok));
    assert_eq!(current(&session, "main"), Some(second));
    assert_eq!(queue(&session, "main"), vec![third]);
}

#[test]
fn a_call_arriving_mid_decision_is_decided_on_once_the_open_decision_closes() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    let first = open_decision(&session, "main");

    let arrival = act(
        &mut session,
        "main",
        Action::Send(call("message", "branch", "main")),
    )
    .unwrap();
    assert_eq!(opened(&arrival).len(), 1);

    let events = decide(&mut session, "main", vec![]).unwrap();
    let second = open_decision(&session, "main");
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
    assert!(queue(&session, "main").is_empty());
    assert_eq!(current(&session, "main"), Some(turn));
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
    let events = decide(
        &mut session,
        "main",
        vec![
            Action::Close(Close::new("b".into(), Outcome::Cancelled)),
            reset("main", None),
        ],
    )
    .unwrap();

    assert!(opened(&events).is_empty());
    assert_eq!(
        closed(&events)[1..],
        [
            ("b".into(), Outcome::Cancelled),
            ("c".into(), Outcome::Cancelled),
        ]
    );
    assert_eq!(current(&session, "main"), Some(turn));
}

#[test]
fn a_sent_call_starts_its_own_tree_and_tells_no_one_when_it_closes() {
    let mut session = session();
    let turn = turn(&mut session, "turn", "main");
    decide(
        &mut session,
        "main",
        vec![
            Action::Send(call("detached", "tool", "main")),
            Action::Close(Close::new(turn.clone(), Outcome::Ok)),
        ],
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
fn no_branch_waits_on_itself_however_indirectly() {
    let mut session = session();
    act(&mut session, "helper", fork("helper", None)).unwrap();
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
        queue(&session, "main"),
        ["asks main", "later"].map(CallId::from)
    );
}
