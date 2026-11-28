mod support;

use serde_json::{from_value, json};
use substructure::{Action, CallId, Command, DECIDE, Decision, Outcome, Refused, Reply};
use support::*;

#[test]
fn an_idle_branch_serves_a_call_by_deciding_under_it() {
    let mut actor = actor();

    let events = send(&mut actor, "turn", "main").unwrap();

    let decision = actor.call(&deciding(&actor, "main")).unwrap().clone();
    assert_eq!(
        opened(&events),
        vec!["turn".to_string(), decision.id.0.clone()]
    );
    assert_eq!(decision.kind, DECIDE);
    assert_eq!(decision.parent, Some(CallId::from("turn")));
    assert_eq!(decision.root, CallId::from("turn"));
    assert_eq!(
        from_value::<Decision>(decision.body).unwrap(),
        Decision {
            branch: name("main"),
            serving: "turn".into(),
            since: 0,
            until: 2,
        }
    );
    assert_eq!(
        actor.branch(&name("main")).unwrap().serving,
        Some("turn".into())
    );
}

#[test]
fn a_branch_ends_its_call_with_a_reply_or_when_nothing_under_it_is_open() {
    let mut actor = actor();
    send(&mut actor, "replied", "main").unwrap();
    let reply = Action::Reply(reply("replied", Outcome::Ok, json!("done")));
    decide(&mut actor, "main", vec![reply]).unwrap();

    send(&mut actor, "quiet", "main").unwrap();
    let events = decide(&mut actor, "main", vec![append("main", "n1")]).unwrap();

    assert_eq!(outcome(&actor, "replied"), Some(Outcome::Ok));
    assert_eq!(closed(&events).last(), Some(&("quiet".into(), Outcome::Ok)));
    assert_eq!(actor.branch(&name("main")).unwrap().serving, None);
}

#[test]
fn a_branch_decides_again_when_a_call_it_made_closes() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![Action::Call(call("model", "model", "main"))],
    )
    .unwrap();
    assert_eq!(actor.branch(&name("main")).unwrap().deciding, None);

    apply(
        &mut actor,
        Command::Reply(reply("model", Outcome::Ok, json!("hi"))),
    )
    .unwrap();

    let second = actor.call(&deciding(&actor, "main")).unwrap();
    let decision: Decision = from_value(second.body.clone()).unwrap();
    assert_eq!(second.parent, Some(CallId::from("turn")));
    assert_eq!((decision.since, decision.until), (2, 6));
    assert_eq!(outcome(&actor, "turn"), None);
}

#[test]
fn a_failed_decision_fails_the_call_it_serves() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();
    send(&mut actor, "next", "main").unwrap();
    let decision = deciding(&actor, "main");

    let timed_out = Reply {
        call: decision,
        outcome: Outcome::TimedOut,
        body: None,
        usage: None,
    };
    apply(&mut actor, Command::Reply(timed_out)).unwrap();

    assert_eq!(outcome(&actor, "turn"), Some(Outcome::TimedOut));
    assert_eq!(
        actor.branch(&name("main")).unwrap().serving,
        Some("next".into())
    );
}

#[test]
fn calls_that_arrive_while_a_branch_is_busy_are_served_first_in_first_out() {
    let mut actor = actor();
    send(&mut actor, "first", "main").unwrap();
    send(&mut actor, "second", "main").unwrap();
    send(&mut actor, "third", "main").unwrap();
    let main = |actor: &substructure::Actor| actor.branch(&name("main")).unwrap().clone();
    assert_eq!(
        main(&actor).mailbox,
        vec![CallId::from("second"), "third".into()]
    );

    decide(&mut actor, "main", vec![]).unwrap();
    decide(&mut actor, "main", vec![]).unwrap();

    assert_eq!(outcome(&actor, "first"), Some(Outcome::Ok));
    assert_eq!(main(&actor).serving, Some("second".into()));
    assert_eq!(main(&actor).mailbox, vec![CallId::from("third")]);
}

#[test]
fn a_call_arriving_mid_decision_is_decided_on_once_the_open_decision_closes() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();
    let first = deciding(&actor, "main");

    let arrival = send(&mut actor, "message", "main").unwrap();
    assert_eq!(opened(&arrival), vec!["message".to_string()]);

    let events = decide(&mut actor, "main", vec![]).unwrap();
    let second = deciding(&actor, "main");
    assert_ne!(first, second);
    assert_eq!(opened(&events), vec![second.0.clone()]);
    assert_eq!(outcome(&actor, "turn"), None);
}

#[test]
fn a_worker_refuses_merges_or_cancels_waiting_calls() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();
    for waiting in ["refused", "merged", "cancelled"] {
        send(&mut actor, waiting, "main").unwrap();
    }
    decide(&mut actor, "main", vec![]).unwrap();

    decide(
        &mut actor,
        "main",
        vec![
            Action::Reply(reply("refused", Outcome::Error, json!("busy"))),
            append("main", "merged message"),
            Action::Reply(reply("merged", Outcome::Ok, json!("merged"))),
            Action::Cancel {
                call: "cancelled".into(),
            },
        ],
    )
    .unwrap();

    assert_eq!(outcome(&actor, "refused"), Some(Outcome::Error));
    assert_eq!(outcome(&actor, "merged"), Some(Outcome::Ok));
    assert_eq!(outcome(&actor, "cancelled"), Some(Outcome::Cancelled));
    assert!(actor.branch(&name("main")).unwrap().mailbox.is_empty());
    assert_eq!(outcome(&actor, "turn"), Some(Outcome::Ok));
}

#[test]
fn a_sent_call_starts_its_own_tree_and_tells_no_one_when_it_closes() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![Action::Send(call("detached", "tool", "main"))],
    )
    .unwrap();
    assert_eq!(outcome(&actor, "turn"), Some(Outcome::Ok));

    let events = apply(
        &mut actor,
        Command::Reply(reply("detached", Outcome::Ok, json!(1))),
    )
    .unwrap();

    let detached = actor.call(&CallId::from("detached")).unwrap();
    assert_eq!(detached.cause, Some("turn".into()));
    assert_eq!(
        (detached.parent.clone(), detached.root.0.as_str()),
        (None, "detached")
    );
    assert_eq!(closed(&events), vec![("detached".into(), Outcome::Ok)]);
}

#[test]
fn a_refused_decision_applies_none_of_its_actions() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();
    let before = actor.clone();

    let refused = decide(
        &mut actor,
        "main",
        vec![
            append("main", "n1"),
            Action::Call(call("lost", "tool", "nowhere")),
        ],
    );

    assert_eq!(refused, Err(Refused::UnknownBranch("nowhere".into())));
    assert_eq!(actor, before);
    assert_eq!(
        apply(
            &mut actor,
            Command::Decide {
                call: "turn".into(),
                actions: vec![]
            }
        ),
        Err(Refused::NotADecision("turn".into()))
    );
    assert_eq!(
        decide(
            &mut actor,
            "main",
            vec![Action::Call(call("d", DECIDE, "main"))]
        ),
        Err(Refused::OpensDecision)
    );
}
