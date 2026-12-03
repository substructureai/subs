mod support;

use std::collections::HashMap;

use substructure_agent::{Error, Llm, Message, Provider, render};
use support::*;

#[test]
fn each_tool_call_and_result_must_pair_up() {
    let asked = || {
        let both = assistant(vec![call("c1", "a"), call("c2", "b")]);
        vec![Message::user("Read both."), both]
    };
    let answered = |more: Vec<Message>| [asked(), more].concat();
    let unanswered = |id| format!("tool call {id} has no result");
    let unasked = "tool result c1 answers no call".to_owned();
    let cases = [
        (asked(), unanswered("c1")),
        (answered(vec![Message::tool("c1", "a")]), unanswered("c2")),
        (
            answered(vec![Message::tool("c1", "a"), Message::user("Stop.")]),
            unanswered("c2"),
        ),
        (
            vec![Message::user("Hi."), Message::tool("c1", "a")],
            unasked.clone(),
        ),
        (
            answered(vec![Message::tool("c1", "a"), Message::tool("c1", "a")]),
            unasked,
        ),
    ];
    let provider = Provider::Anthropic;
    let (call, settings, none) = (model_call(provider), settings(provider), HashMap::new());
    for (path, reason) in cases {
        let rendered = render(&path, &call, &settings, &Llm::new(provider), &none);
        assert_eq!(rendered, Err(Error::Failed(reason)));
    }
}
