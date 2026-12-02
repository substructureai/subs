mod support;

use serde_json::{Value, json};
use substructure::{Action, BRANCH, Branch, Call, Event, Node, NodeId, Outcome, Time};
use substructure_agent::{MODEL, Message, Provider, TOOL, decide};
use support::*;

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

fn opened(call: Call) -> Event {
    Event::CallOpened {
        at: Time(0),
        call,
        body: Value::Null,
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

fn main_at(tip: &str) -> Branch {
    Branch {
        name: "main".into(),
        tip: Some(NodeId::from(tip)),
        worker: "default".into(),
        current: Some(call("turn", BRANCH, None)),
        ..Branch::default()
    }
}

fn appends(actions: &[Action]) -> Vec<Message> {
    let bodies = actions.iter().filter_map(|action| match action {
        Action::Append { body, .. } => Some(serde_json::from_value(body.clone()).unwrap()),
        _ => None,
    });
    bodies.collect()
}

#[test]
fn tool_results_wait_for_every_call_and_go_in_call_order() {
    let template = model_call(Provider::Anthropic);
    let asked = assistant(vec![call_part("t1"), call_part("t2")]);
    let mut events = vec![
        appended("asked", &asked),
        opened(call("c1", TOOL, Some("asked"))),
        opened(call("c2", TOOL, Some("asked"))),
        closed(
            call("c2", TOOL, Some("asked")),
            Outcome::Error,
            json!("denied"),
        ),
    ];
    assert_eq!(decide(&events, &main_at("asked"), &template), []);

    events.push(closed(
        call("c1", TOOL, Some("asked")),
        Outcome::Ok,
        json!({"size": 1}),
    ));
    let actions = decide(&events, &main_at("asked"), &template);

    let failed = Message {
        error: true,
        ..Message::tool("t2", "denied")
    };
    assert_eq!(
        appends(&actions),
        [Message::tool("t1", r#"{"size":1}"#), failed]
    );
    let Some(Action::Call(model)) = actions.last() else {
        panic!("the model is called last");
    };
    let Action::Append { node, .. } = &actions[1] else {
        panic!("the second result is appended second");
    };
    assert_eq!(
        (model.kind.as_str(), model.from.as_ref()),
        (MODEL, Some(node))
    );
}

#[test]
fn events_the_tip_has_caught_up_with_change_nothing() {
    let template = model_call(Provider::Anthropic);
    let asked = assistant(vec![call_part("t1")]);
    let events = [
        opened(call("turn", BRANCH, None)),
        opened(call("m1", MODEL, Some("question"))),
        closed(
            call("m1", MODEL, Some("question")),
            Outcome::Ok,
            serde_json::to_value(&asked).unwrap(),
        ),
        appended("asked", &asked),
        opened(call("c1", TOOL, Some("asked"))),
        closed(call("c1", TOOL, Some("asked")), Outcome::Ok, json!("a")),
    ];
    assert_eq!(decide(&events, &main_at("result"), &template), []);
}

fn call_part(id: &str) -> substructure_agent::Part {
    support::call(id, "a")
}
