mod support;

use std::collections::HashMap;

use serde_json::{Value, json};
use substructure_agent::{Error, Message, ModelCall, Provider, Settings, render};
use support::*;

const PROVIDERS: [Provider; 2] = [Provider::Anthropic, Provider::Openai];

fn request(provider: Provider, call: &ModelCall, settings: &Settings) -> Value {
    let path = [Message::user("Hi")];
    let bytes = render(&path, call, settings, provider, &HashMap::new()).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn settings_are_only_what_the_call_asks_for() {
    for provider in PROVIDERS {
        let plain = Settings {
            system: "You help.".into(),
            ..Settings::default()
        };
        let given = Settings {
            max_tokens: Some(8000),
            effort: Some("high".into()),
            cache_ttl: Some("24h".into()),
            ..plain.clone()
        };
        let call = ModelCall {
            cache_key: Some("session-1".into()),
            ..model_call(provider)
        };
        let expected = match provider {
            Provider::Anthropic => json!({
                "max_tokens": 8000,
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": "high"},
            }),
            Provider::Openai => json!({
                "max_completion_tokens": 8000,
                "reasoning_effort": "high",
                "prompt_cache_key": "session-1",
                "prompt_cache_retention": "24h",
            }),
        };

        let asked = request(provider, &call, &given);
        let unasked = request(provider, &model_call(provider), &plain);

        let asked = asked.as_object().unwrap();
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(asked[key], *value, "{key}");
        }
        let settings = [
            "max_tokens",
            "max_completion_tokens",
            "thinking",
            "output_config",
            "reasoning_effort",
            "prompt_cache_key",
            "prompt_cache_retention",
            "temperature",
        ];
        for key in settings {
            assert_eq!(asked.contains_key(key), expected.get(key).is_some());
            assert_eq!(unasked.get(key), None, "{key}");
        }
    }
    let brief = Settings {
        cache_ttl: Some("5m".into()),
        ..settings(Provider::Openai)
    };
    let brief = request(Provider::Openai, &model_call(Provider::Openai), &brief);
    assert_eq!(brief["prompt_cache_retention"], "in_memory");
}

#[test]
fn a_stream_that_fails_or_stops_short_is_an_error() {
    for provider in PROVIDERS {
        let stream = match provider {
            Provider::Anthropic => include_str!("streams/anthropic.sse"),
            Provider::Openai => include_str!("streams/openai.sse"),
        };
        let lines: Vec<&str> = stream.lines().collect();
        let cut = lines[..lines.len() / 2].join("\n");
        let ended = "the stream ended before the message did".to_owned();
        assert_eq!(parse(provider, &cut).unwrap_err(), Error::Unfinished(ended));
    }
    let anthropic = |kind| json!({"type": "error", "error": {"type": kind, "message": "No."}});
    let openai = |code: Value| json!({"error": {"code": code, "message": "No."}});
    let failures = [
        (Provider::Anthropic, anthropic("overloaded_error"), true),
        (
            Provider::Anthropic,
            anthropic("invalid_request_error"),
            false,
        ),
        (Provider::Openai, openai(json!(502)), true),
        (Provider::Openai, openai(json!("server_error")), true),
        (Provider::Openai, openai(json!(400)), false),
    ];
    for (provider, event, retried) in failures {
        let failed = parse(provider, &sse(&[event])).unwrap_err();
        assert_eq!(matches!(failed, Error::Unfinished(_)), retried, "{failed}");
    }
}
