mod support;

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use substructure_agent::{Config, Error, Message, ModelCall, Part, Provider, Stop, render};
use support::*;

/// What `call` asks of `provider`, with a cache key only `call` can give.
fn request(provider: Provider, call: &ModelCall, settings: &Config) -> Value {
    let path = [Message::user("Hi")];
    let target = target(provider, settings);
    let bytes = render(&path, call, settings, &target, &HashMap::new()).unwrap();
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
    let plain = Config {
        max_tokens: None,
        effort: None,
        ..config(Provider::Anthropic)
    };
    let given = Config {
        max_tokens: Some(8000),
        effort: Some("high".into()),
        cache_ttl: Some("24h".into()),
        ..config(Provider::Anthropic)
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
            ..ModelCall::default()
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
        let plain = request(provider, &ModelCall::default(), &plain);
        assert_eq!(set(plain), Map::new());
    }
    let brief = Config {
        cache_ttl: Some("5m".into()),
        ..plain
    };
    let brief = request(Provider::Openai, &ModelCall::default(), &brief);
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
fn a_stop_is_one_string_and_reads_back() {
    let stops = [
        (Stop::End, "end"),
        (Stop::ToolUse, "tool_use"),
        (Stop::MaxTokens, "max_tokens"),
        (Stop::Refusal, "refusal"),
        (Stop::Other("pause_turn".into()), "pause_turn"),
    ];
    for (stop, text) in stops {
        let written = serde_json::to_value(&stop).unwrap();
        assert_eq!(written, json!(text));
        assert_eq!(serde_json::from_value::<Stop>(written).unwrap(), stop);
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
    let sent = |provider| {
        let bytes = rendered(provider, &[message.clone()], &config(provider), &contents);
        serde_json::from_slice::<Value>(&bytes.unwrap()).unwrap()
    };

    let anthropic = sent(Provider::Anthropic);
    assert_eq!(anthropic["messages"][0]["content"][1]["type"], "document");
    assert_eq!(anthropic["messages"][0]["content"][1].get("title"), None);
    let sent = sent(Provider::Openai);
    assert_eq!(
        sent["messages"][1]["content"][1]["file"]["filename"],
        "document.pdf"
    );
}
