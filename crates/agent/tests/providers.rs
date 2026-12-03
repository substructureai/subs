mod support;

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use substructure_agent::{Error, Llm, Message, ModelCall, Part, Provider, Settings, render};
use support::*;

const PROVIDERS: [Provider; 2] = [Provider::Anthropic, Provider::Openai];

fn request(provider: Provider, call: &ModelCall, settings: &Settings) -> Value {
    let path = [Message::user("Hi")];
    let bytes = render(&path, call, settings, &Llm::new(provider), &HashMap::new()).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Every request setting either provider has.
const SETTINGS: [&str; 8] = [
    "max_tokens",
    "max_completion_tokens",
    "thinking",
    "output_config",
    "reasoning_effort",
    "prompt_cache_key",
    "prompt_cache_retention",
    "temperature",
];

#[test]
fn settings_are_only_what_the_call_asks_for() {
    let plain = Settings::default();
    let given = Settings {
        max_tokens: Some(8000),
        effort: Some("high".into()),
        cache_ttl: Some("24h".into()),
        ..Settings::default()
    };
    let set = |request: Value| -> Map<String, Value> {
        let set = SETTINGS
            .iter()
            .filter_map(|key| Some((key.to_string(), request.get(key)?.clone())));
        set.collect()
    };
    for provider in PROVIDERS {
        let call = ModelCall {
            cache_key: Some("session-1".into()),
            ..model_call(provider)
        };
        let expected = match provider {
            Provider::Anthropic => json!({
                "max_tokens": 8000,
                "thinking": {"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}},
                "output_config": {"effort": "high"},
            }),
            Provider::Openai => json!({
                "max_completion_tokens": 8000,
                "reasoning_effort": "high",
                "prompt_cache_key": "session-1",
                "prompt_cache_retention": "24h",
            }),
        };

        assert_eq!(json!(set(request(provider, &call, &given))), expected);
        assert_eq!(
            set(request(provider, &model_call(provider), &plain)),
            Map::new()
        );
    }
    let brief = Settings {
        cache_ttl: Some("5m".into()),
        ..plain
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
        (Provider::Anthropic, anthropic("api_error"), true),
        (Provider::Anthropic, anthropic("rate_limit_error"), false),
        (Provider::Openai, openai(json!(502)), true),
        (Provider::Openai, openai(json!("server_error")), true),
        (Provider::Openai, openai(json!(400)), false),
    ];
    for (provider, event, retried) in failures {
        let failed = parse(provider, &sse(&[event])).unwrap_err();
        assert_eq!(matches!(failed, Error::Unfinished(_)), retried, "{failed}");
    }
}

#[test]
fn a_pdf_with_no_name_has_no_title_and_is_document_pdf_to_openai() {
    let (mut pdf, (hash, bytes)) = blob(b"%PDF-1.7", "application/pdf", "spec.pdf");
    if let Part::Blob { name, .. } = &mut pdf {
        *name = None;
    }
    let mut message = Message::user("Read it.");
    message.content.push(pdf);
    let contents = HashMap::from([(hash, bytes)]);
    let render = |provider| {
        let settings = settings(provider);
        render(
            &[message.clone()],
            &model_call(provider),
            &settings,
            &Llm::new(provider),
            &contents,
        )
    };

    let sent: Value = serde_json::from_slice(&render(Provider::Anthropic).unwrap()).unwrap();
    assert_eq!(sent["messages"][0]["content"][1]["type"], "document");
    assert_eq!(sent["messages"][0]["content"][1].get("title"), None);
    let sent: Value = serde_json::from_slice(&render(Provider::Openai).unwrap()).unwrap();
    assert_eq!(
        sent["messages"][1]["content"][1]["file"]["filename"],
        "document.pdf"
    );
}
