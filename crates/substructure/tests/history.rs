mod support;

use serde_json::json;
use substructure::{Action, Event, Move, NewCall, Outcome, Refused};
use support::*;

fn made_from(id: &str, kind: &str, branch: &str, node: &str) -> NewCall {
    NewCall {
        from: Some(node.into()),
        ..call(id, kind, branch)
    }
}

fn path(actor: &substructure::Actor, branch: &str) -> Vec<String> {
    let tip = actor.branch(&name(branch)).unwrap().tip.clone().unwrap();
    actor
        .path(&tip)
        .iter()
        .map(|node| node.id.0.clone())
        .collect()
}

#[test]
fn a_close_appends_nothing_and_the_maker_appends_what_it_wants() {
    let mut actor = actor();
    send_turn(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            append("question"),
            Action::Call(made_from("model", "model", "main", "question")),
        ],
    )
    .unwrap();

    let events = act(
        &mut actor,
        Action::Reply(reply("model", Outcome::Ok, json!("an answer"))),
    )
    .unwrap();
    decide(&mut actor, "main", vec![append("answer")]).unwrap();

    let appended = |event: &Event| matches!(event, Event::NodeAppended { .. });
    assert_eq!(closed(&events), vec![("model".into(), Outcome::Ok)]);
    assert!(!events.iter().any(appended));
    assert_eq!(path(&actor, "main"), vec!["question", "answer"]);
}

#[test]
fn a_call_is_made_only_from_its_makers_path() {
    let mut actor = actor();
    send_turn(&mut actor, "turn", "main").unwrap();
    let keep_turn_open = Action::Call(call("keep", "tool", "main"));
    let left_behind = vec![append("question"), append("elsewhere"), keep_turn_open];
    decide(&mut actor, "main", left_behind).unwrap();
    let rewind = Move {
        tip: Some("question".into()),
        ..create("main", None)
    };
    act(&mut actor, Action::Move(rewind)).unwrap();
    send_turn(&mut actor, "next", "main").unwrap();

    let off_path = decide(
        &mut actor,
        "main",
        vec![Action::Call(made_from("tool", "tool", "main", "elsewhere"))],
    );
    let from_outside = act(
        &mut actor,
        Action::Send(made_from("outside", "tool", "main", "question")),
    );
    let sent = decide(
        &mut actor,
        "main",
        vec![Action::Send(made_from(
            "detached", "tool", "main", "question",
        ))],
    );

    assert_eq!(
        off_path,
        Err(Refused::OffPath {
            node: "elsewhere".into(),
            branch: name("main"),
        })
    );
    assert_eq!(from_outside, Err(Refused::Outside));
    assert!(sent.is_ok());
}

#[test]
fn moving_a_branch_cancels_the_calls_it_made_from_nodes_that_left_its_path() {
    let mut actor = actor();
    send_turn(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            append("kept"),
            append("dropped"),
            Action::Call(made_from("still needed", "tool", "main", "kept")),
            Action::Call(made_from("stale", "tool", "main", "dropped")),
        ],
    )
    .unwrap();

    let rewind = Move {
        branch: name("main"),
        tip: Some("kept".into()),
        worker: None,
    };
    let events = act(&mut actor, Action::Move(rewind)).unwrap();

    assert_eq!(closed(&events), vec![("stale".into(), Outcome::Cancelled)]);
    assert_eq!(outcome(&actor, "still needed"), None);
    assert_eq!(path(&actor, "main"), vec!["kept"]);
}
