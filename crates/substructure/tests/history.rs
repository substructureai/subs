mod support;

use serde_json::json;
use substructure::{Action, Command, Move, NewCall, NodeId, Outcome, Refused};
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
fn a_reply_to_a_call_made_from_a_node_becomes_the_next_node_on_the_makers_branch() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            append("main", "question"),
            Action::Call(made_from("model", "model", "main", "question")),
        ],
    )
    .unwrap();
    apply(
        &mut actor,
        Command::Reply(reply("model", Outcome::Ok, json!("use a helper"))),
    )
    .unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            Action::Move(create("helper", Some("question"))),
            Action::Call(made_from("subagent", "branch", "helper", "model")),
        ],
    )
    .unwrap();

    let reply = Action::Reply(reply("subagent", Outcome::Ok, json!("summary")));
    decide(&mut actor, "helper", vec![reply]).unwrap();

    assert_eq!(path(&actor, "main"), vec!["question", "model", "subagent"]);
    assert_eq!(path(&actor, "helper"), vec!["question"]);
    let answer = actor.path(&NodeId::from("subagent")).pop().unwrap().clone();
    assert_eq!(answer.answers, Some("subagent".into()));
    assert_eq!(answer.body, json!("summary"));
}

#[test]
fn a_call_is_made_from_a_node_on_its_makers_path() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();

    let refused = decide(
        &mut actor,
        "main",
        vec![
            Action::Move(create("other", None)),
            append("other", "elsewhere"),
            Action::Call(made_from("tool", "tool", "main", "elsewhere")),
        ],
    );

    assert_eq!(
        refused,
        Err(Refused::OffPath {
            node: "elsewhere".into(),
            branch: name("main"),
        })
    );
}

#[test]
fn moving_a_branch_cancels_the_calls_it_made_from_nodes_that_left_its_path() {
    let mut actor = actor();
    send(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            append("main", "kept"),
            append("main", "dropped"),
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
    let events = apply(&mut actor, Command::Move(rewind)).unwrap();

    assert_eq!(closed(&events), vec![("stale".into(), Outcome::Cancelled)]);
    assert_eq!(outcome(&actor, "still needed"), None);
    assert_eq!(path(&actor, "main"), vec!["kept"]);
}
