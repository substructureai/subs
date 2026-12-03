mod support;

use std::sync::Arc;

use actor_host::{Blob, Run};

use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, Branch, Call, DECIDE, Event, NewCall, Node, NodeId, Outcome, Time,
};
use substructure_agent::{
    Context, FILES, File, Limits, MCP, MODEL, Manifest, Message, Mode, ModelCall, Part, Provider,
    Role, Rules, Settings, State, Subagent, Turn, Worker, read_attachment, subagent_tools,
};
use support::host::{SESSION, blobs, host_with, toolbox};
use support::*;
use tempfile::tempdir;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// What the default worker does for request `turn` on `main` at `tip`.
async fn decide(context: &[Event], new: &[Event], tip: &str) -> Vec<Action> {
    let dir = tempdir().unwrap();
    let worker = Worker(toolbox(Arc::new(Manifest::default()), blobs(dir.path())));
    let branch = Branch {
        name: "main".into(),
        tip: Some(tip.into()),
        ..Branch::default()
    };
    let mut turn = Turn::new(branch, "turn".into(), context, new);
    turn.keep_answers(unanswered(context.iter().chain(new), tip));
    let rules = Rules {
        limits: Limits::default(),
        text: None,
        max_depth: 2,
        subagent_tools: Default::default(),
        compact_at: 0.8,
    };
    blobs(dir.path()).put(offered().bytes()).await.unwrap();
    blobs(dir.path()).put(PNG.to_vec()).await.unwrap();
    let run = Run {
        host: host_with(
            dir.path(),
            Arc::new(Manifest::default()),
            |t| Arc::new(Worker(t)),
            vec![],
        ),
        session: SESSION.into(),
        call: call("decision", DECIDE, None),
        body: Value::Null,
        attempt: 1,
    };
    let mut state = State::default();
    let actions = worker
        .turn(&run, &turn, &model_call(), &rules, &mut state)
        .await;
    actions.unwrap().list
}

/// The tool calls of the last answer on the path to `tip`, the nodes
/// appended up to it, that no result after it answers.
fn unanswered<'a>(events: impl Iterator<Item = &'a Event>, tip: &str) -> Vec<String> {
    let mut path = Vec::new();
    for event in events {
        if let Event::NodeAppended { node, .. } = event {
            path.push(serde_json::from_value::<Message>(node.body.clone()).unwrap());
            if node.id.0 == tip {
                break;
            }
        }
    }
    let answer = path.iter().rposition(|message| message.role != Role::Tool);
    let Some(answer) = answer else {
        return Vec::new();
    };
    let answered: Vec<_> = path[answer..]
        .iter()
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    let calls = path[answer]
        .tool_calls()
        .into_iter()
        .map(|(id, ..)| id.to_owned());
    calls.filter(|id| !answered.contains(id)).collect()
}

/// The settings the model is asked with, and a subagent `helper` forked
/// from the caller's path.
fn offered() -> Settings {
    let mut settings = settings(Provider::Anthropic);
    settings.offer(read_attachment()).unwrap();
    let helper = Subagent {
        agent: "helper".into(),
        description: None,
        context: Context::Fork,
        mode: Mode::Blocking,
    };
    for tool in subagent_tools(&[helper], Default::default()) {
        settings.offer(tool).unwrap();
    }
    settings
}

/// A call of the model with `offered`, stored.
fn model_call() -> ModelCall {
    ModelCall {
        llm: "claude".into(),
        model: model(Provider::Anthropic).into(),
        settings: Blob::new(&offered().bytes()).hash,
        cache_key: None,
    }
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
        opened(call("m1", MODEL, Some("question")), json!(model_call())),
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

#[tokio::test(flavor = "multi_thread")]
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

#[tokio::test(flavor = "multi_thread")]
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

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_waited_starts_when_its_turn_comes() {
    let waited = [opened(call("turn", BRANCH, None), json!("And then?"))];
    let actions = decide(&waited, &[], "before").await;
    assert_eq!(appends(&actions), [Message::user("And then?")]);
    assert!(matches!(&actions[1], Action::Call(model) if model.kind == MODEL));
}

#[tokio::test(flavor = "multi_thread")]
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

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_the_model_was_not_offered_fails_and_the_model_is_asked_again() {
    let answer = assistant(vec![Part::ToolCall {
        id: "t1".into(),
        name: "rm".into(),
        arguments: "{}".into(),
    }]);
    let question = call("m1", MODEL, Some("question"));
    let context = [
        opened(call("turn", BRANCH, None), json!("Clean up.")),
        appended("question", &Message::user("Clean up.")),
        opened(question.clone(), json!(model_call())),
    ];
    let new = [closed(question, Outcome::Ok, json!(answer))];

    let actions = decide(&context, &new, "question").await;

    let failed = Message::failed("t1", "no tool is named rm");
    assert_eq!(appends(&actions), [answer, failed]);
    assert!(matches!(&actions[2], Action::Call(model) if model.kind == MODEL));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_result_answers_the_model_after_the_catalog_drops_its_tool() {
    let answer = assistant(vec![Part::ToolCall {
        id: "t1".into(),
        name: "read_attachment".into(),
        arguments: json!({"blob": "h"}).to_string(),
    }]);
    let read = json!({"name": "read_attachment", "arguments": {"blob": "h"}, "tool_call_id": "t1"});
    let context = [
        opened(call("turn", BRANCH, None), json!("Read it.")),
        appended("question", &Message::user("Read it.")),
        opened(call("m1", MODEL, Some("question")), json!(model_call())),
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

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_counts_what_its_decision_showed_before_it_started() {
    let (image, _) = blob(PNG, "image/png", "shot.png");
    let forks = assistant(vec![Part::ToolCall {
        id: "t3".into(),
        name: "helper".into(),
        arguments: json!({"task": "Look."}).to_string(),
    }]);
    let mut context = asked();
    context.push(opened(
        call("m2", MODEL, Some("asked")),
        json!(model_call()),
    ));
    let new = [
        closed(call("c1", MCP, Some("asked")), Outcome::Ok, json!([image])),
        closed(call("m2", MODEL, Some("asked")), Outcome::Ok, json!(forks)),
    ];

    let actions = decide(&context, &new, "asked").await;

    let fork = actions.iter().find_map(|action| match action {
        Action::Call(call) if call.kind == BRANCH => Some(call),
        _ => None,
    });
    let base64 = (PNG.len() as u64).div_ceil(3) * 4;
    assert_eq!(fork.expect("the fork is called").body["shown"], base64);
}

#[test]
fn counts_past_the_largest_number_saturate() {
    let rules = Rules {
        limits: Limits {
            max_request: Some(1 << 20),
            ..Limits::default()
        },
        text: None,
        max_depth: 2,
        subagent_tools: Default::default(),
        compact_at: 0.8,
    };
    let png = File {
        hash: "h",
        mime: "image/png",
        name: None,
        bytes: PNG,
    };
    let named = rules.not_shown(&png, &mut { u64::MAX });
    assert_eq!(
        named.as_deref(),
        Some("A file (image/png, 8 bytes) is not shown.")
    );
    let read = json!({"name": "read_attachment", "arguments": {"start_line": u64::MAX}});
    let mut actions = [Action::Call(NewCall {
        kind: FILES.into(),
        body: read,
        ..Default::default()
    })];
    rules.clamp(&mut actions);
    let Action::Call(call) = &actions[0] else {
        unreachable!()
    };
    assert_eq!(call.body["arguments"]["end_line"], u64::MAX);
}
