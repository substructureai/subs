mod support;

use substructure_agent::{Error, Message, Provider, render};
use support::*;

#[test]
fn a_tool_call_must_be_answered_before_anything_else() {
    let call = model_call(Provider::Anthropic);
    let asked = [
        Message::user("Read both."),
        calling("", &[("c1", "a"), ("c2", "b")]),
    ];
    let unanswered = Err(Error::Unanswered("c2".into()));
    assert_eq!(render(&asked, &call), Err(Error::Unanswered("c1".into())));
    assert_eq!(
        render(&[&asked[..], &[Message::tool("c1", "a")]].concat(), &call),
        unanswered
    );
    let interrupted = [
        &asked[..],
        &[Message::tool("c1", "a"), Message::user("Stop.")],
    ]
    .concat();
    assert_eq!(render(&interrupted, &call), unanswered);
}

#[test]
fn a_tool_result_must_answer_an_open_call() {
    let call = model_call(Provider::Openai);
    let stray = [Message::user("Hi."), Message::tool("c1", "a")];
    assert_eq!(render(&stray, &call), Err(Error::Unasked("c1".into())));
    let twice = [
        Message::user("Read it."),
        calling("", &[("c1", "a")]),
        Message::tool("c1", "a"),
        Message::tool("c1", "a"),
    ];
    assert_eq!(render(&twice, &call), Err(Error::Unasked("c1".into())));
}
