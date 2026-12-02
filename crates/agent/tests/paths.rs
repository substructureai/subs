mod support;

use std::collections::HashMap;

use substructure_agent::{Error, Message, Provider, render};
use support::*;

#[test]
fn a_tool_call_must_be_answered_before_anything_else() {
    let settings = settings(Provider::Anthropic);
    let asked = [
        Message::user("Read both."),
        assistant(vec![call("c1", "a"), call("c2", "b")]),
    ];
    let unanswered = Err(Error::Unanswered("c2".into()));
    assert_eq!(
        render(
            &asked,
            &model_call(Provider::Anthropic),
            &settings,
            Provider::Anthropic,
            &HashMap::new()
        ),
        Err(Error::Unanswered("c1".into()))
    );
    assert_eq!(
        render(
            &[&asked[..], &[Message::tool("c1", "a")]].concat(),
            &model_call(Provider::Anthropic),
            &settings,
            Provider::Anthropic,
            &HashMap::new()
        ),
        unanswered
    );
    let interrupted = [
        &asked[..],
        &[Message::tool("c1", "a"), Message::user("Stop.")],
    ]
    .concat();
    assert_eq!(
        render(
            &interrupted,
            &model_call(Provider::Anthropic),
            &settings,
            Provider::Anthropic,
            &HashMap::new()
        ),
        unanswered
    );
}

#[test]
fn a_tool_result_must_answer_an_open_call() {
    let settings = settings(Provider::Openai);
    let stray = [Message::user("Hi."), Message::tool("c1", "a")];
    assert_eq!(
        render(
            &stray,
            &model_call(Provider::Anthropic),
            &settings,
            Provider::Anthropic,
            &HashMap::new()
        ),
        Err(Error::Unasked("c1".into()))
    );
    let twice = [
        Message::user("Read it."),
        assistant(vec![call("c1", "a")]),
        Message::tool("c1", "a"),
        Message::tool("c1", "a"),
    ];
    assert_eq!(
        render(
            &twice,
            &model_call(Provider::Anthropic),
            &settings,
            Provider::Anthropic,
            &HashMap::new()
        ),
        Err(Error::Unasked("c1".into()))
    );
}
