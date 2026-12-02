mod support;

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use substructure::{Action, BRANCH, Branch, Call, Event, Node, NodeId, Outcome, Time};
use substructure_agent::{
    FILES, MCP, MODEL, Manifest, McpExecutor, Message, ModelCall, Part, Profile, Provider, Rules,
    Toolbox, Turn, Worker, read_attachment,
};
use support::host::{MAX_TEXT_PART, blobs, profiles};
use support::*;
use tempfile::tempdir;

/// What the default worker does for request `turn` on `main` at `tip`.
async fn decide(context: &[Event], new: &[Event], tip: &str) -> Vec<Action> {
    let dir = tempdir().unwrap();
    let worker = worker(dir.path());
    let branch = Branch {
        name: "main".into(),
        tip: Some(tip.into()),
        ..Branch::default()
    };
    let turn = Turn::new(branch, "turn".into(), context, new);
    let mut rules = Rules {
        profile: Profile::default(),
        text: None,
        shown: 0,
    };
    let mut settings = settings(Provider::Anthropic);
    settings.offer(read_attachment()).unwrap();
    let call = ModelCall {
        llm: "claude".into(),
        model: model(Provider::Anthropic).into(),
        settings: "settings".into(),
        cache_key: None,
    };
    let actions = worker.turn(&turn, &call, &settings, &mut rules).await;
    actions.unwrap().list
}

fn worker(dir: &Path) -> Worker {
    let catalog = Arc::new(Manifest::default());
    let mcp = Arc::new(McpExecutor::new(catalog.clone(), blobs(dir), MAX_TEXT_PART));
    Worker(Toolbox::new(
        catalog.clone(),
        blobs(dir),
        mcp,
        profiles(catalog),
    ))
}

fn call(id: &str, kind: &str, from: Option<&str>) -> Call {
    Call {
        id: id.into(),
        kind: kind.into(),
        branch: "main".into(),
        maker: Some("main".into()),
        parent: (kind != BRANCH).then(|| "turn".into()),
        root: "turn".into(),
        cause: None,
        from: from.map(Into::into),
        trace: None,
        deadline: None,
    }
}

fn opened(call: Call, body: Value) -> Event {
    Event::CallOpened {
        at: Time(0),
        call,
        body,
    }
}

fn closed(call: Call, outcome: Outcome, body: Value) -> Event {
    Event::CallClosed {
        at: Time(0),
        call,
        outcome,
        body: Some(body),
        attributes: None,
        by: None,
    }
}

fn appended(id: &str, message: &Message) -> Event {
    Event::NodeAppended {
        at: Time(0),
        node: Node {
            id: id.into(),
            parent: None,
            body: serde_json::to_value(message).unwrap(),
            depth: 0,
        },
        branch: "main".into(),
        by: "decision".into(),
    }
}

fn appends(actions: &[Action]) -> Vec<Message> {
    let bodies = actions.iter().filter_map(|action| match action {
        Action::Append { body, .. } => Some(serde_json::from_value(body.clone()).unwrap()),
        _ => None,
    });
    bodies.collect()
}

fn read(id: &str, path: &str) -> Value {
    json!({"name": "read", "arguments": {"path": path}, "tool_call_id": id, "server": "files"})
}

/// A turn whose model asked for tools `t1` and `t2`, made as `c1` and `c2`
/// from node `asked`.
fn asked() -> Vec<Event> {
    let answer = assistant(vec![support::call("t1", "a"), support::call("t2", "b")]);
    vec![
        opened(call("turn", BRANCH, None), json!("Read a and b.")),
        appended("question", &Message::user("Read a and b.")),
        opened(call("m1", MODEL, Some("question")), Value::Null),
        closed(
            call("m1", MODEL, Some("question")),
            Outcome::Ok,
            serde_json::to_value(&answer).unwrap(),
        ),
        appended("asked", &answer),
        opened(call("c1", MCP, Some("asked")), read("t1", "a")),
        opened(call("c2", MCP, Some("asked")), read("t2", "b")),
    ]
}

#[tokio::test]
async fn results_go_in_as_they_close_and_the_model_is_asked_after_the_last() {
    let second = closed(
        call("c2", MCP, Some("asked")),
        Outcome::Error,
        json!("denied"),
    );
    let actions = decide(&asked(), std::slice::from_ref(&second), "asked").await;
    assert_eq!(appends(&actions), [Message::failed("t2", "denied")]);
    assert_eq!(actions.len(), 1);

    let Action::Append { node, body } = &actions[0] else {
        panic!("an append");
    };
    let mut context = asked();
    context.extend([
        second,
        appended(&node.0, &serde_json::from_value(body.clone()).unwrap()),
    ]);
    let first = closed(
        call("c1", MCP, Some("asked")),
        Outcome::Ok,
        json!({"size": 1}),
    );
    let actions = decide(&context, &[first], &node.0).await;

    assert_eq!(appends(&actions), [Message::tool("t1", r#"{"size":1}"#)]);
    let (Action::Append { node, .. }, Action::Call(model)) = (&actions[0], &actions[1]) else {
        panic!("the result, then the model");
    };
    assert_eq!(
        (model.kind.as_str(), model.from.as_ref()),
        (MODEL, Some(node))
    );
}

#[tokio::test]
async fn after_a_reset_the_model_is_asked_from_the_tip_once_nothing_is_in_flight() {
    let reset = Event::BranchReset {
        at: Time(0),
        branch: "main".into(),
        tip: Some("question".into()),
        by: None,
    };
    let cancelled = |id: &str| {
        closed(
            call(id, MCP, Some("asked")),
            Outcome::Cancelled,
            Value::Null,
        )
    };
    let question = NodeId::from("question");
    let actions = decide(&asked(), &[reset.clone(), cancelled("c1")], "question").await;
    assert_eq!(actions, [], "c2 is still in flight");

    let new = [reset, cancelled("c1"), cancelled("c2")];
    let actions = decide(&asked(), &new, "question").await;
    assert_eq!(appends(&actions), []);
    let [Action::Call(model)] = &actions[..] else {
        panic!("one call");
    };
    assert_eq!(
        (model.kind.as_str(), model.from.as_ref()),
        (MODEL, Some(&question))
    );
}

#[tokio::test]
async fn a_request_that_waited_starts_when_its_turn_comes() {
    let waited = [opened(call("turn", BRANCH, None), json!("And then?"))];
    let actions = decide(&waited, &[], "before").await;
    assert_eq!(appends(&actions), [Message::user("And then?")]);
    assert!(matches!(&actions[1], Action::Call(model) if model.kind == MODEL));
}

#[tokio::test]
async fn a_call_of_a_kind_it_does_not_know_is_in_flight_and_once_it_closes_the_model_is_asked() {
    let question = call("i1", "interrupt", Some("asked"));
    let mut context = asked();
    context.push(opened(question.clone(), json!({"text": "Go on?"})));
    let results = [
        closed(call("c1", MCP, Some("asked")), Outcome::Ok, json!("a")),
        closed(call("c2", MCP, Some("asked")), Outcome::Ok, json!("b")),
    ];
    let actions = decide(&context, &results, "asked").await;
    assert_eq!(appends(&actions).len(), 2);
    assert_eq!(
        actions.len(),
        2,
        "no model call while the interrupt is open"
    );

    let Action::Append { node: tip, .. } = &actions[1] else {
        panic!("an append");
    };
    context.extend(results);
    for (action, message) in actions.iter().zip(appends(&actions)) {
        let Action::Append { node, .. } = action else {
            panic!("an append");
        };
        context.push(appended(&node.0, &message));
    }
    let answered = closed(question, Outcome::Ok, json!({"choice": "yes"}));
    let actions = decide(&context, &[answered], &tip.0).await;
    let [Action::Call(model)] = &actions[..] else {
        panic!("one call: {actions:?}");
    };
    assert_eq!(
        (model.kind.as_str(), model.from.as_ref()),
        (MODEL, Some(tip))
    );
}

#[tokio::test]
async fn a_tool_the_agent_does_not_have_fails_and_the_model_is_asked_again() {
    let answer = assistant(vec![Part::ToolCall {
        id: "t1".into(),
        name: "rm".into(),
        arguments: json!({}),
    }]);
    let question = call("m1", MODEL, Some("question"));
    let context = [
        opened(call("turn", BRANCH, None), json!("Clean up.")),
        appended("question", &Message::user("Clean up.")),
        opened(question.clone(), Value::Null),
    ];
    let new = [closed(question, Outcome::Ok, json!(answer))];

    let actions = decide(&context, &new, "question").await;

    let failed = Message::failed("t1", "no tool is named rm");
    assert_eq!(appends(&actions), [answer, failed]);
    assert!(matches!(&actions[2], Action::Call(model) if model.kind == MODEL));
}

#[tokio::test]
async fn a_tool_result_answers_the_model_after_the_catalog_drops_its_tool() {
    let answer = assistant(vec![Part::ToolCall {
        id: "t1".into(),
        name: "read_attachment".into(),
        arguments: json!({"blob": "h"}),
    }]);
    let read = json!({"name": "read_attachment", "arguments": {"blob": "h"}, "tool_call_id": "t1"});
    let context = [
        opened(call("turn", BRANCH, None), json!("Read it.")),
        appended("question", &Message::user("Read it.")),
        opened(call("m1", MODEL, Some("question")), Value::Null),
        closed(
            call("m1", MODEL, Some("question")),
            Outcome::Ok,
            json!(answer),
        ),
        appended("asked", &answer),
        opened(call("c1", FILES, Some("asked")), read),
    ];
    let new = [closed(
        call("c1", FILES, Some("asked")),
        Outcome::Ok,
        json!("one"),
    )];

    let actions = decide(&context, &new, "asked").await;

    assert_eq!(appends(&actions), [Message::tool("t1", "one")]);
    assert!(matches!(&actions[1], Action::Call(model) if model.kind == MODEL));
}

#[tokio::test]
async fn a_read_is_clamped_in_its_call_and_the_answer_is_stored_as_given() {
    let read = |id: &str, arguments: Value| Part::ToolCall {
        id: id.into(),
        name: "read_attachment".into(),
        arguments,
    };
    let answer = assistant(vec![
        read("t1", json!({"blob": "h"})),
        read(
            "t2",
            json!({"blob": "h", "start_line": 50, "end_line": 5000}),
        ),
        read("t3", json!({"blob": "h", "start_line": 2, "end_line": 3})),
    ]);
    let reply = serde_json::to_vec(&answer).unwrap();
    let question = call("m1", MODEL, Some("question"));
    let context = [
        opened(call("turn", BRANCH, None), json!("Read it.")),
        appended("question", &Message::user("Read it.")),
        opened(question.clone(), Value::Null),
    ];
    let new = [closed(
        question,
        Outcome::Ok,
        serde_json::from_slice(&reply).unwrap(),
    )];

    let actions = decide(&context, &new, "question").await;

    let Action::Append { body, .. } = &actions[0] else {
        panic!("the answer first: {actions:?}");
    };
    let stored: Message = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(serde_json::to_vec(&stored).unwrap(), reply);
    let ranges: Vec<(Value, Value)> = actions[1..]
        .iter()
        .map(|action| match action {
            Action::Call(call) if call.kind == FILES => {
                let arguments = &call.body["arguments"];
                (
                    arguments["start_line"].clone(),
                    arguments["end_line"].clone(),
                )
            }
            action => panic!("a files call: {action:?}"),
        })
        .collect();
    assert_eq!(
        ranges,
        [
            (json!(1), json!(2000)),
            (json!(50), json!(2049)),
            (json!(2), json!(3)),
        ]
    );
}
