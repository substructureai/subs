mod support;

use substructure_agent::{Contents, Error, Message, Provider};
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
    for (path, reason) in cases {
        let refused = rendered(provider, &path, &config(provider), &Contents::new());
        assert_eq!(refused, Err(Error::Failed(reason)));
    }
}
