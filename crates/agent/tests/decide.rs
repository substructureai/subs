mod support;

use serde_json::{Value, json};
use substructure::{Action, BRANCH, Call, Event, Node, Outcome, Time};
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
        opened(call("c1", TOOL, Some("asked")), json!({"id": "t1"})),
        opened(call("c2", TOOL, Some("asked")), json!({"id": "t2"})),
    ]
}

#[test]
fn results_go_in_as_they_close_and_the_model_is_asked_after_the_last() {
    let template = model_call(Provider::Anthropic);
    let turn = "turn".into();
    let second = closed(
        call("c2", TOOL, Some("asked")),
        Outcome::Error,
        json!("denied"),
    );
    let actions = decide(
        &asked(),
        std::slice::from_ref(&second),
        Some(&"asked".into()),
        &turn,
        &template,
    );
    let failed = Message {
        error: true,
        ..Message::tool("t2", "denied")
    };
    assert_eq!(appends(&actions), [failed]);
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
        call("c1", TOOL, Some("asked")),
        Outcome::Ok,
        json!({"size": 1}),
    );
    let actions = decide(&context, &[first], Some(node), &turn, &template);

    assert_eq!(appends(&actions), [Message::tool("t1", r#"{"size":1}"#)]);
    let (Action::Append { node, .. }, Action::Call(model)) = (&actions[0], &actions[1]) else {
        panic!("the result, then the model");
    };
    assert_eq!(
        (model.kind.as_str(), model.from.as_ref()),
        (MODEL, Some(node))
    );
}

#[test]
fn after_a_reset_the_model_is_asked_from_the_tip_once_nothing_is_in_flight() {
    let template = model_call(Provider::Anthropic);
    let reset = Event::BranchReset {
        at: Time(0),
        branch: "main".into(),
        tip: Some("question".into()),
        by: None,
    };
    let cancelled = |id: &str| {
        closed(
            call(id, TOOL, Some("asked")),
            Outcome::Cancelled,
            Value::Null,
        )
    };
    let question = "question".into();
    let actions = decide(
        &asked(),
        &[reset.clone(), cancelled("c1")],
        Some(&question),
        &"turn".into(),
        &template,
    );
    assert_eq!(actions, [], "c2 is still in flight");

    let new = [reset, cancelled("c1"), cancelled("c2")];
    let actions = decide(&asked(), &new, Some(&question), &"turn".into(), &template);
    assert_eq!(appends(&actions), []);
    let [Action::Call(model)] = &actions[..] else {
        panic!("one call");
    };
    assert_eq!(
        (model.kind.as_str(), model.from.as_ref()),
        (MODEL, Some(&question))
    );
}

#[test]
fn a_request_that_waited_starts_when_its_turn_comes() {
    let template = model_call(Provider::Anthropic);
    let waited = [opened(call("turn", BRANCH, None), json!("And then?"))];
    let actions = decide(
        &waited,
        &[],
        Some(&"before".into()),
        &"turn".into(),
        &template,
    );
    assert_eq!(appends(&actions), [Message::user("And then?")]);
    assert!(matches!(&actions[1], Action::Call(model) if model.kind == MODEL));
}

#[test]
fn a_call_of_a_kind_it_does_not_know_is_in_flight_and_its_close_is_ignored() {
    let template = model_call(Provider::Anthropic);
    let turn = "turn".into();
    let question = call("i1", "interrupt", Some("asked"));
    let mut context = asked();
    context.push(opened(question.clone(), json!({"text": "Go on?"})));
    let results = [
        closed(call("c1", TOOL, Some("asked")), Outcome::Ok, json!("a")),
        closed(call("c2", TOOL, Some("asked")), Outcome::Ok, json!("b")),
    ];
    let actions = decide(&context, &results, Some(&"asked".into()), &turn, &template);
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
    let actions = decide(&context, &[answered], Some(tip), &turn, &template);
    assert_eq!(actions, []);
}
