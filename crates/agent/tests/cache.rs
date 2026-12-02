mod support;

use substructure_agent::{Message, Provider, render};
use support::*;

const PROVIDERS: [Provider; 2] = [Provider::Anthropic, Provider::Openai];

#[test]
fn the_same_path_and_call_render_the_same_bytes() {
    for provider in PROVIDERS {
        let call = model_call(provider);
        let path = conversation(provider);
        let stored: Vec<Message> =
            serde_json::from_slice(&serde_json::to_vec(&path).unwrap()).unwrap();
        let first = render(&path, &call).unwrap();
        assert_eq!(first, render(&path, &call).unwrap());
        assert_eq!(first, render(&stored, &call).unwrap());
    }
}

#[test]
fn appending_to_a_path_keeps_the_earlier_request_as_a_prefix() {
    for provider in PROVIDERS {
        let call = model_call(provider);
        let path = conversation(provider);
        let requests: Vec<Vec<u8>> = (1..=path.len())
            .filter_map(|end| render(&path[..end], &call).ok())
            .collect();
        assert!(requests.len() > 4);
        for (i, earlier) in requests.iter().enumerate() {
            for later in &requests[i + 1..] {
                assert_extends(later, earlier);
            }
        }
    }
}

#[test]
fn paths_forked_from_one_node_render_alike_up_to_it() {
    for provider in PROVIDERS {
        let call = model_call(provider);
        let path = conversation(provider);
        for at in [4, 5] {
            let shared = render(&path[..at], &call).unwrap();
            let one = [&path[..at], &[Message::user("Open lib.rs")]].concat();
            let other = [&path[..at], &[Message::user("Never mind.")]].concat();
            assert_extends(&render(&one, &call).unwrap(), &shared);
            assert_extends(&render(&other, &call).unwrap(), &shared);
        }
    }
}

#[test]
fn a_summary_or_subagent_from_a_fork_shares_the_parents_request() {
    for provider in PROVIDERS {
        let call = model_call(provider);
        let parent = conversation(provider);
        for at in [4, 9] {
            let shared = render(&parent[..at], &call).unwrap();
            let child = [
                &parent[..at],
                &[Message::user("Summarize the work so far.")],
            ]
            .concat();
            assert_extends(&render(&parent, &call).unwrap(), &shared);
            assert_extends(&render(&child, &call).unwrap(), &shared);
        }
    }
}
