mod support;

use std::sync::Arc;

use substructure_host::{Database, Run};

use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, Branch, Call, Commit, DECIDE, Event, NewCall, Node, NodeId, Outcome, Store,
    Time,
};
use substructure_agent::{
    Actions, Config, Connections, FILES, File, MCP, MODEL, Manifest, Message, ModelCall, Part,
    Provider, Subagent, Toolbox, Turn, Worker, read_attachment, subagent_tool,
};
use support::host::{SESSION, blobs, host, owner};
use support::*;
use tempfile::tempdir;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// What the default worker does for request `turn` on `main` at `tip`,
/// with `context` stored before the decision's range and `new` in it.
async fn decide(context: &[Event], new: &[Event], tip: &str) -> Vec<Action> {
    let dir = tempdir().unwrap();
    let catalog = Arc::new(Manifest::default());
    let connections = Arc::new(Connections::new(catalog, 1 << 20, None).unwrap());
    let worker = Worker(Toolbox::new(blobs(dir.path()), connections));
    let host = host(dir.path(), Arc::new(Manifest::default()));
    blobs(dir.path())
        .put(&owner().tenant, PNG.to_vec())
        .await
        .unwrap();
    let branch = Branch {
        name: "main".into(),
        tip: Some(tip.into()),
        ..Branch::default()
    };
    let commit = Commit {
        at: 0,
        events: chained(context.iter().chain(new)),
        branches: vec![branch],
    };
    let db = Database::open(dir.path().join("sessions.db")).unwrap();
    db.session(SESSION).commit(&commit).unwrap();
    let (since, until) = (context.len(), context.len() + new.len());
    let run = Run {
        host,
        session: SESSION.into(),
        owner: owner(),
        call: call("decision", DECIDE, None),
        body: json!({"branch": "main", "current": "turn", "since": since, "until": until}),
        attempt: 1,
    };
    let turn = Turn::read(&run).await.unwrap();
    let mut actions = Actions::new(&turn);
    let config = offered();
    let turned = worker.turn(&run, &turn, &mut actions, &config);
    turned.await.unwrap();
    actions.list
}

/// `events`, each node appended the child of the one appended before it.
fn chained<'a>(events: impl Iterator<Item = &'a Event>) -> Vec<Event> {
    let mut last: Option<Node> = None;
    let chain = |mut event: Event| {
        if let Event::NodeAppended { node, .. } = &mut event {
            node.parent = last.as_ref().map(|last| last.id.clone());
            node.depth = last.as_ref().map_or(0, |last| last.depth + 1);
            last = Some(node.clone());
        }
        event
    };
    events.cloned().map(chain).collect()
}

/// The path's config, with a subagent `helper`.
fn offered() -> Config {
    let mut config = config(Provider::Anthropic);
    config.offer(read_attachment(), false).unwrap();
    let helper = Subagent {
        name: "helper".into(),
        description: "Helps.".into(),
        agent: Some("helper".into()),
        config: None,
    };
    let tool = subagent_tool(std::slice::from_ref(&helper)).unwrap();
    config.offer(tool, false).unwrap();
    config.subagents.push(helper);
    config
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
        opened(
            call("turn", BRANCH, None),
            json!({"content": "Read a and b."}),
        ),
        appended("question", &Message::user("Read a and b.")),
        opened(
            call("m1", MODEL, Some("question")),
            json!(ModelCall::default()),
        ),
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
    let waited = [
        appended("before", &Message::assistant("Before.")),
        opened(call("turn", BRANCH, None), json!({"content": "And then?"})),
    ];
    let actions = decide(&waited, &[], "before").await;
    assert_eq!(appends(&actions), [Message::user("And then?")]);
    assert!(matches!(&actions[1], Action::Call(model) if model.kind == MODEL));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_of_a_kind_it_does_not_know_is_in_flight_and_once_it_closes_the_model_is_asked() {
    let question = call("i1", "interrupt", Some("asked"));
    let mut context = asked();
    context.push(opened(question.clone(), json!({"content": "Go on?"})));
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
        opened(call("turn", BRANCH, None), json!({"content": "Clean up."})),
        appended("question", &Message::user("Clean up.")),
        opened(question.clone(), json!(ModelCall::default())),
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
        opened(call("turn", BRANCH, None), json!({"content": "Read it."})),
        appended("question", &Message::user("Read it.")),
        opened(
            call("m1", MODEL, Some("question")),
            json!(ModelCall::default()),
        ),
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

#[test]
fn a_read_from_the_largest_line_saturates() {
    let config = config(Provider::Anthropic);
    let read = json!({"name": "read_attachment", "arguments": {"start_line": u64::MAX}});
    let mut actions = [Action::Call(NewCall {
        kind: FILES.into(),
        body: read,
        ..Default::default()
    })];
    config.clamp(&mut actions);
    let Action::Call(call) = &actions[0] else {
        unreachable!()
    };
    assert_eq!(call.body["arguments"]["end_line"], u64::MAX);
}

#[test]
fn a_file_not_shown_names_read_attachment_only_if_the_path_offers_it() {
    let file = File {
        hash: "h",
        mime: "text/plain",
        name: None,
        bytes: b"text",
    };
    let mut config = Config {
        max_inline: Some(1),
        ..config(Provider::Anthropic)
    };
    let named = "A file (text/plain, 4 bytes) is not shown.";
    assert_eq!(config.name(&file), named);

    config.max_inline = None;
    config.offer(read_attachment(), false).unwrap();
    let read = format!("{named} Read it with read_attachment, blob h.");
    assert_eq!(config.name(&file), read);
}

/// A turn whose model gave `helper` a task in the background as `t1`, made
/// as `b1` on branch `h1`, and was asked again, as `m2`, from its result.
fn started() -> Vec<Event> {
    let task = json!({"agent": "helper", "task": "Look.", "background": true});
    let answer = assistant(vec![Part::ToolCall {
        id: "t1".into(),
        name: "subagent".into(),
        arguments: task.to_string(),
    }]);
    vec![
        opened(
            call("turn", BRANCH, None),
            json!({"content": "Look into it."}),
        ),
        appended("question", &Message::user("Look into it.")),
        opened(
            call("m1", MODEL, Some("question")),
            json!(ModelCall::default()),
        ),
        closed(
            call("m1", MODEL, Some("question")),
            Outcome::Ok,
            json!(answer),
        ),
        appended("asked", &answer),
        opened(
            helper(),
            json!({"task": "Look.", "depth": 1, "background": true}),
        ),
        appended("started", &Message::tool("t1", "helper is working as h1.")),
        opened(
            call("m2", MODEL, Some("started")),
            json!(ModelCall::default()),
        ),
    ]
}

fn helper() -> Call {
    Call {
        branch: "h1".into(),
        parent: Some("turn".into()),
        ..call("b1", BRANCH, None)
    }
}

fn heard() -> Message {
    Message {
        call_id: Some("b1".into()),
        ..Message::user("h1 answered: Two papers.")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_answer_waits_out_a_model_call_and_comes_after_its_answer() {
    let answered = closed(
        helper(),
        Outcome::Ok,
        json!(Message::assistant("Two papers.")),
    );
    let actions = decide(&started(), std::slice::from_ref(&answered), "started").await;
    assert_eq!(actions, [], "m2 is in flight");

    let mut context = started();
    context.push(answered);
    let noted = Message::assistant("Noted.");
    let new = [closed(
        call("m2", MODEL, Some("started")),
        Outcome::Ok,
        json!(noted),
    )];
    let actions = decide(&context, &new, "started").await;

    assert_eq!(appends(&actions), [noted, heard()]);
    assert!(matches!(&actions[2], Action::Call(model) if model.kind == MODEL));
    assert_eq!(actions.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_waits_for_its_background_subagent_and_ends_once_it_is_heard() {
    let noted = Message::assistant("Noted.");
    let m2 = call("m2", MODEL, Some("started"));
    let new = [closed(m2.clone(), Outcome::Ok, json!(noted))];
    let actions = decide(&started(), &new, "started").await;
    assert_eq!(appends(&actions), std::slice::from_ref(&noted));
    assert_eq!(actions.len(), 1, "no close and no model call");

    let mut context = started();
    context.extend([
        closed(m2, Outcome::Ok, json!(noted)),
        appended("noted", &noted),
        closed(
            helper(),
            Outcome::Ok,
            json!(Message::assistant("Two papers.")),
        ),
        appended("heard", &heard()),
        opened(
            call("m3", MODEL, Some("heard")),
            json!(ModelCall::default()),
        ),
    ]);
    let done = Message::assistant("Done.");
    let new = [closed(
        call("m3", MODEL, Some("heard")),
        Outcome::Ok,
        json!(done),
    )];
    let actions = decide(&context, &new, "heard").await;

    assert_eq!(appends(&actions), [done]);
    assert!(matches!(&actions[1], Action::Close(close) if close.call.0 == "turn"));
}
