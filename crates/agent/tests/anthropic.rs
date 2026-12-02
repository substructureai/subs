mod support;

use std::collections::HashMap;

use serde_json::{Value, json};
use substructure_agent::{
    Delta, Error, File, Message, Part, Profile, Provider, Rules, Settings, Stop, Usage, render,
};
use support::*;

fn request(path: &[Message], settings: &Settings) -> Value {
    serde_json::from_slice(
        &render(
            path,
            &model_call(Provider::Anthropic),
            settings,
            Provider::Anthropic,
            &HashMap::new(),
        )
        .unwrap(),
    )
    .unwrap()
}

fn kinds(turn: &Value) -> Vec<&str> {
    let blocks = turn["content"].as_array().unwrap();
    blocks.iter().map(|b| b["type"].as_str().unwrap()).collect()
}

/// The last block of the last turn.
fn tip(request: &Value) -> String {
    let turns = request["messages"].as_array().unwrap();
    let blocks = turns.last().unwrap()["content"].as_array().unwrap();
    format!("/messages/{}/content/{}", turns.len() - 1, blocks.len() - 1)
}

#[test]
fn breakpoints_sit_on_the_system_the_last_tool_and_the_last_two_user_turns() {
    let given = Settings {
        cache_ttl: Some("1h".into()),
        ..settings(Provider::Anthropic)
    };
    for bytes in requests(
        &conversation(Provider::Anthropic),
        &given,
        Provider::Anthropic,
        &HashMap::new(),
    ) {
        let request: Value = serde_json::from_slice(&bytes).unwrap();
        let turns = request["messages"].as_array().unwrap();
        let mut expected = vec![
            "/system/0".to_string(),
            "/tools/1".to_string(),
            tip(&request),
        ];
        let last = turns.len() - 1;
        if let Some(user) = turns[..last].iter().rposition(|t| t["role"] == "user") {
            let blocks = turns[user]["content"].as_array().unwrap();
            expected.push(format!("/messages/{user}/content/{}", blocks.len() - 1));
        }
        expected.sort();
        let mut found = Vec::new();
        breakpoints(&request, String::new(), &mut found);
        found.sort();
        assert_eq!(found, expected);
        assert!(found.len() <= 4);
        for at in found {
            let cache = &request.pointer(&at).unwrap()["cache_control"];
            assert_eq!(*cache, json!({"type": "ephemeral", "ttl": "1h"}));
        }
    }
}

fn breakpoints(value: &Value, at: String, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if map.contains_key("cache_control") {
                found.push(at.clone());
            }
            for (key, value) in map {
                breakpoints(value, format!("{at}/{key}"), found);
            }
        }
        Value::Array(items) => {
            for (i, value) in items.iter().enumerate() {
                breakpoints(value, format!("{at}/{i}"), found);
            }
        }
        _ => {}
    }
}

#[test]
fn the_next_request_reads_back_what_the_last_one_wrote() {
    let requests = requests(
        &conversation(Provider::Anthropic),
        &settings(Provider::Anthropic),
        Provider::Anthropic,
        &HashMap::new(),
    );
    for pair in requests.windows(2) {
        let [earlier, later] =
            [&pair[0], &pair[1]].map(|b| serde_json::from_slice::<Value>(b).unwrap());
        let written = tip(&earlier);
        assert!(
            later
                .pointer(&written)
                .unwrap()
                .get("cache_control")
                .is_some(),
            "{written}"
        );
    }
}

#[test]
fn a_turn_renders_in_the_order_it_was_produced() {
    let given = settings(Provider::Anthropic);
    let ours = request(&conversation(Provider::Anthropic), &given);
    assert_eq!(
        kinds(&ours["messages"][1]),
        ["thinking", "text", "tool_use", "thinking", "tool_use"]
    );
    let results = &ours["messages"][2]["content"];
    assert_eq!(results[0].get("is_error"), None);
    assert_eq!(results[1]["is_error"], true);

    let theirs = request(&conversation(Provider::Openai), &given);
    assert_eq!(
        kinds(&theirs["messages"][1]),
        ["text", "tool_use", "tool_use"]
    );
}

#[test]
fn settings_are_only_what_the_call_asks_for() {
    let path = [Message::user("Hi")];
    let asked = request(&path, &settings(Provider::Anthropic));
    assert_eq!(asked["max_tokens"], 64_000);
    assert_eq!(
        asked["system"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(asked["thinking"], json!({"type": "adaptive"}));
    assert_eq!(asked["output_config"], json!({"effort": "high"}));
    let given = Settings {
        effort: None,
        max_tokens: Some(8000),
        ..settings(Provider::Anthropic)
    };
    let plain = request(&path, &given);
    assert_eq!(plain["max_tokens"], 8000);
    for key in ["thinking", "output_config", "temperature"] {
        assert_eq!(plain.get(key), None, "{key}");
    }
    let unbounded = Settings {
        max_tokens: None,
        ..settings(Provider::Anthropic)
    };
    let call = model_call(Provider::Anthropic);
    let refused = render(
        &path,
        &call,
        &unbounded,
        Provider::Anthropic,
        &HashMap::new(),
    );
    assert_eq!(refused, Err(Error::NoMaxTokens));
}

#[test]
fn a_streamed_reply_renders_back_as_the_next_assistant_turn() {
    let (deltas, reply) =
        parse(Provider::Anthropic, include_str!("streams/anthropic.sse")).unwrap();
    assert_eq!(
        deltas,
        [
            Delta::Reasoning("The user wants ".into()),
            Delta::Reasoning("the file.".into()),
            Delta::Text("I'll read ".into()),
            Delta::Text("it.".into()),
        ]
    );
    assert_eq!(reply.stop, Stop::ToolUse);
    assert_eq!(
        reply.usage,
        Usage {
            input: 12,
            output: 40,
            cache_read: 1000,
            cache_write: 50
        }
    );

    let stored: Message =
        serde_json::from_value(serde_json::to_value(&reply.message).unwrap()).unwrap();
    let path = [
        Message::user("Read lib.rs"),
        stored,
        Message::tool("toolu_01", "mod a;"),
    ];
    assert_eq!(
        request(&path, &settings(Provider::Anthropic))["messages"][1],
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "The user wants the file.", "signature": "EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds"},
            {"type": "text", "text": "I'll read it."},
            {"type": "tool_use", "id": "toolu_01", "name": "read", "input": {"path": "src/lib.rs"}},
        ]})
    );
}

#[test]
fn thinking_between_tool_calls_comes_back_where_it_was() {
    let sse = sse(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"A"}}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"read","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"signature_delta","signature":"B"}}),
        json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"t2","name":"read","input":{}}}),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"b\"}"}}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
    ]);
    let (_, reply) = parse(Provider::Anthropic, &sse).unwrap();
    let path = [
        Message::user("Read a and b"),
        reply.message,
        Message::tool("t1", "A"),
        Message::tool("t2", "B"),
    ];
    let request = request(&path, &settings(Provider::Anthropic));
    assert_eq!(
        kinds(&request["messages"][1]),
        ["thinking", "tool_use", "thinking", "tool_use"]
    );
}

#[test]
fn a_cut_off_tool_call_is_sent_an_object_input() {
    let sse = sse(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"src/li"}}),
        json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}),
    ]);
    let (_, reply) = parse(Provider::Anthropic, &sse).unwrap();
    assert!(
        matches!(&reply.message.content[0], Part::ToolCall { arguments, .. } if arguments == "{\"path\":\"src/li")
    );
    let path = [
        Message::user("Read it"),
        reply.message,
        Message::tool("t1", "error: truncated"),
    ];
    let request = request(&path, &settings(Provider::Anthropic));
    assert_eq!(request["messages"][1]["content"][0]["input"], json!({}));
}

#[test]
fn a_stream_that_fails_or_stops_short_is_an_error() {
    let failed = sse(&[
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ]);
    assert_eq!(
        parse(Provider::Anthropic, &failed).unwrap_err(),
        Error::Overloaded("overloaded_error: Overloaded".into())
    );
    let stream = include_str!("streams/anthropic.sse");
    let cut = &stream[..stream.find("event: message_delta").unwrap()];
    assert_eq!(
        parse(Provider::Anthropic, cut).unwrap_err(),
        Error::Unfinished
    );
}

#[test]
fn files_render_as_their_blocks_and_one_not_shown_is_left_out() {
    let (path, contents) = attached(Provider::Anthropic);
    let given = settings(Provider::Anthropic);
    let bytes = render(
        &path[..1],
        &model_call(Provider::Anthropic),
        &given,
        Provider::Anthropic,
        &contents,
    )
    .unwrap();
    let request: Value = serde_json::from_slice(&bytes).unwrap();

    let content = &request["messages"][0]["content"];
    assert_eq!(content[1]["type"], "image");
    let notes =
        json!({"type": "text", "media_type": "text/plain", "data": "# Notes\nRead src first.\n"});
    assert_eq!(content[2]["type"], "document");
    assert_eq!(content[2]["source"], notes);
    assert_eq!(content[2]["title"], "notes.md");
    assert_eq!(content[3]["type"], "document");
    assert_eq!(content[3]["title"], "spec.pdf");
    assert_eq!(content[3]["source"]["data"], "JVBERi0xLjc=");
    assert_eq!(content[4]["text"], "File log.txt is not shown.");
    assert_eq!(content.as_array().unwrap().len(), 5);

    let bytes = render(
        &path[..4],
        &model_call(Provider::Anthropic),
        &given,
        Provider::Anthropic,
        &contents,
    )
    .unwrap();
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    let result = &request["messages"][2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["content"][1]["type"], "image");
    assert_eq!(result["content"][2]["type"], "document");
    assert_eq!(result["content"][2]["source"], notes);
}

#[test]
fn an_empty_text_file_is_refused_and_the_default_worker_names_it() {
    let (file, (hash, bytes)) = blob(b"", "text/plain", "empty.txt");
    let mut message = Message::user("See the file.");
    message.content.push(file);
    let given = settings(Provider::Anthropic);
    let contents = HashMap::from([(hash.clone(), bytes)]);

    let refused = render(
        &[message],
        &model_call(Provider::Anthropic),
        &given,
        Provider::Anthropic,
        &contents,
    );

    assert_eq!(refused, Err(Error::Unsendable("an empty file".into())));
    let rules = Rules {
        profile: Profile::default(),
        text: None,
        lines: 100,
    };
    let empty = File {
        hash: &hash,
        mime: "text/plain",
        name: Some("empty.txt"),
        bytes: &[],
    };
    let named = rules.not_shown(&empty);
    assert_eq!(
        named.as_deref(),
        Some("File empty.txt (text/plain) is empty.")
    );
}
