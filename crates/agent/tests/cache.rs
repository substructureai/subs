mod support;

use substructure_agent::{Message, Provider, render};
use support::*;

const PROVIDERS: [Provider; 2] = [Provider::Anthropic, Provider::Openai];

#[test]
fn the_same_path_and_call_render_the_same_bytes() {
    for provider in PROVIDERS {
        let given = settings(provider);
        for (path, contents) in cases(provider) {
            let stored: Vec<Message> =
                serde_json::from_slice(&serde_json::to_vec(&path).unwrap()).unwrap();
            let first = render(&path, &model_call(provider), &given, provider, &contents).unwrap();
            assert_eq!(
                first,
                render(&path, &model_call(provider), &given, provider, &contents).unwrap()
            );
            assert_eq!(
                first,
                render(&stored, &model_call(provider), &given, provider, &contents).unwrap()
            );
        }
    }
}

#[test]
fn appending_to_a_path_keeps_the_earlier_request_as_a_prefix() {
    for provider in PROVIDERS {
        for (path, contents) in cases(provider) {
            let requests = requests(&path, &settings(provider), provider, &contents);
            assert_eq!(requests.len(), 5);
            for (i, earlier) in requests.iter().enumerate() {
                for later in &requests[i + 1..] {
                    assert_extends(later, earlier);
                }
            }
        }
    }
}

#[test]
fn paths_forked_from_one_node_render_alike_up_to_it() {
    for provider in PROVIDERS {
        let given = settings(provider);
        for (path, contents) in cases(provider) {
            for at in [4, 6, 8] {
                let shared = render(
                    &path[..at],
                    &model_call(provider),
                    &given,
                    provider,
                    &contents,
                )
                .unwrap();
                for (answer, next) in [("Done.", "Next?"), ("Stopped.", "Why?")] {
                    let fork = [
                        &path[..at],
                        &[Message::assistant(answer), Message::user(next)],
                    ]
                    .concat();
                    let fork =
                        render(&fork, &model_call(provider), &given, provider, &contents).unwrap();
                    assert_extends(&fork, &shared);
                }
            }
        }
    }
}

#[test]
fn a_summary_or_subagent_from_a_fork_shares_the_parents_request() {
    for provider in PROVIDERS {
        let given = settings(provider);
        for (parent, contents) in cases(provider) {
            let render = |path: &[Message]| {
                render(path, &model_call(provider), &given, provider, &contents).unwrap()
            };
            for (asked_at, answered_at) in [(4, 5), (8, 9)] {
                let asked = render(&parent[..asked_at]);
                let child = [
                    &parent[..answered_at],
                    &[Message::user("Summarize the work so far.")],
                ]
                .concat();
                assert_extends(&render(&parent), &asked);
                assert_extends(&render(&child), &asked);
            }
        }
    }
}
