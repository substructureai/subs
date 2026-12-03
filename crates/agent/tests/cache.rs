mod support;

use serde_json::json;
use substructure_agent::{CLIENT, Message, Provider, Tool, render};
use support::*;

const PROVIDERS: [Provider; 2] = [Provider::Anthropic, Provider::Openai];

#[test]
fn the_same_path_and_call_render_the_same_bytes() {
    for provider in PROVIDERS {
        let given = settings(provider);
        for (path, contents) in cases(provider) {
            let render = |path: &[Message]| {
                render(
                    path,
                    &model_call(provider),
                    &given,
                    &target(provider),
                    &contents,
                )
                .unwrap()
            };
            let stored: Vec<Message> =
                serde_json::from_slice(&serde_json::to_vec(&path).unwrap()).unwrap();
            assert_eq!(render(&path), render(&path));
            assert_eq!(render(&path), render(&stored));
        }
    }
}

/// With a deferred tool, and the search tools.
#[test]
fn appending_to_a_path_keeps_the_earlier_request_as_a_prefix() {
    for provider in PROVIDERS {
        let mut given = settings(provider);
        let grep = Tool::new("grep", "grep a path", json!({"type": "object"}), CLIENT);
        given
            .offer(Tool {
                defer: true,
                ..grep
            })
            .unwrap();
        given.offer_search().unwrap();
        for (path, contents) in cases(provider) {
            let requests = requests(&path, &given, provider, &contents);
            assert_eq!(requests.len(), 5);
            for (i, earlier) in requests.iter().enumerate() {
                for later in &requests[i + 1..] {
                    assert_extends(later, earlier);
                }
            }
        }
    }
}

/// Another answer, or a summary or subagent asked after the answer, as
/// the parent's path plus a user message.
#[test]
fn paths_forked_from_one_node_share_the_request_up_to_it() {
    for provider in PROVIDERS {
        let given = settings(provider);
        for (path, contents) in cases(provider) {
            let render = |path: &[Message]| {
                render(
                    path,
                    &model_call(provider),
                    &given,
                    &target(provider),
                    &contents,
                )
                .unwrap()
            };
            for at in [4, 8] {
                let asked = render(&path[..at]);
                let answers = [Message::assistant("Stopped."), Message::user("Why?")];
                let other = [&path[..at], &answers].concat();
                let summary = Message::user("Summarize the work so far.");
                let child = [&path[..=at], &[summary]].concat();
                assert_extends(&render(&other), &asked);
                assert_extends(&render(&child), &asked);
            }
        }
    }
}
