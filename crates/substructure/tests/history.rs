mod support;

use serde_json::json;
use substructure::{Action, Move, NewCall, NodeId, Outcome, Refused};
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
    act(
        &mut actor,
        Action::Reply(reply("model", Outcome::Ok, json!("use a helper"))),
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
fn only_a_call_is_made_from_a_node_and_only_from_its_makers_path() {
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
    let sent_by_worker = decide(
        &mut actor,
        "main",
        vec![Action::Send(made_from(
            "detached", "tool", "main", "question",
        ))],
    );
    let sent_from_outside = act(
        &mut actor,
        Action::Send(made_from("outside", "tool", "main", "question")),
    );

    assert_eq!(
        off_path,
        Err(Refused::OffPath {
            node: "elsewhere".into(),
            branch: name("main"),
        })
    );
    assert_eq!(
        sent_by_worker,
        Err(Refused::SentFromNode("detached".into()))
    );
    assert_eq!(
        sent_from_outside,
        Err(Refused::SentFromNode("outside".into()))
    );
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

/// main asked a model, which answered with a tool call to grep.
fn asked_for_grep() -> substructure::Actor {
    let mut actor = actor();
    send_turn(&mut actor, "turn", "main").unwrap();
    decide(
        &mut actor,
        "main",
        vec![
            append("question"),
            Action::Call(made_from("first model", "model", "main", "question")),
        ],
    )
    .unwrap();
    act(
        &mut actor,
        Action::Reply(reply("first model", Outcome::Ok, json!("grep"))),
    )
    .unwrap();
    actor
}

fn grep() -> Action {
    Action::Call(made_from("grep", "tool", "main", "first model"))
}

#[test]
fn a_model_call_is_refused_while_a_call_made_from_its_path_has_no_answer_on_it() {
    let mut actor = asked_for_grep();
    let model = |from| Action::Call(made_from("next model", "model", "main", from));

    let early = decide(&mut actor, "main", vec![grep(), model("first model")]);
    decide(&mut actor, "main", vec![grep()]).unwrap();
    let waiting = actor.unanswered(&"first model".into()).cloned();

    act(
        &mut actor,
        Action::Reply(reply("grep", Outcome::Ok, json!("found"))),
    )
    .unwrap();
    let answered = decide(&mut actor, "main", vec![model("grep")]);

    assert_eq!(early, Err(Refused::Unanswered("grep".into())));
    assert_eq!(waiting, Some("grep".into()));
    assert!(answered.is_ok());
}

#[test]
fn a_fork_seals_calls_whose_answers_landed_on_another_branch() {
    let mut actor = asked_for_grep();
    decide(&mut actor, "main", vec![grep()]).unwrap();
    act(
        &mut actor,
        Action::Move(create("fork", Some("first model"))),
    )
    .unwrap();
    act(
        &mut actor,
        Action::Reply(reply("grep", Outcome::Ok, json!("found"))),
    )
    .unwrap();
    send_turn(&mut actor, "fork turn", "fork").unwrap();
    let model = |from| Action::Call(made_from("fork model", "model", "fork", from));

    let unsealed = decide(&mut actor, "fork", vec![model("first model")]);
    let seal = Action::Append {
        node: "stub".into(),
        body: json!("not run on this fork"),
        answers: Some("grep".into()),
    };
    let sealed = decide(&mut actor, "fork", vec![seal, model("stub")]);

    assert_eq!(unsealed, Err(Refused::Unanswered("grep".into())));
    assert!(sealed.is_ok());
}
