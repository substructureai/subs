#![allow(dead_code)]

pub mod mcp;
pub mod provider;

use serde_json::{Value, json};
use substructure_agent::{
    Delta, Error, Message, ModelCall, Parser, Part, Provider, Reply, Role, Tool, Worker, render,
};

/// A current model with an effort, so thinking settings are in the bytes.
pub fn model_call(provider: Provider) -> ModelCall {
    let (llm, model, effort) = match provider {
        Provider::Anthropic => ("claude", "claude-opus-5-5", "high"),
        Provider::Openai => ("gpt", "gpt-5.1", "medium"),
    };
    ModelCall {
        llm: llm.into(),
        provider,
        model: model.into(),
        system: "You are a careful engineer.".into(),
        tools: vec![tool("ls"), tool("read")],
        max_tokens: None,
        effort: Some(effort.into()),
        cache_key: None,
        cache_ttl: None,
    }
}

/// An agent whose tools are on server `files`.
pub fn worker(mut template: ModelCall) -> Worker {
    let tools = std::mem::take(&mut template.tools);
    Worker::new(template, vec![("files".into(), tools)]).unwrap()
}

fn tool(name: &str) -> Tool {
    Tool {
        name: name.into(),
        description: format!("{name} a path"),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    }
}

pub fn call(id: &str, path: &str) -> Part {
    Part::ToolCall {
        id: id.into(),
        name: "read".into(),
        arguments: json!({ "path": path }),
    }
}

pub fn thought(provider: Provider, text: &str) -> Part {
    Part::Reasoning {
        provider,
        block: json!({"type": "thinking", "thinking": text, "signature": "c2ln"}),
    }
}

pub fn assistant(content: Vec<Part>) -> Message {
    Message {
        content,
        ..Message::assistant("")
    }
}

/// Parallel tool calls with thinking between them and one failing, then a
/// turn with one call.
pub fn conversation(provider: Provider) -> Vec<Message> {
    vec![
        Message::user("What's in src?"),
        assistant(vec![
            thought(provider, "Look first."),
            Part::Text {
                text: "Let me look.".into(),
            },
            call("c1", "src"),
            thought(provider, "And the readme."),
            call("c2", "README"),
        ]),
        Message::tool("c1", "lib.rs main.rs"),
        Message {
            error: true,
            ..Message::tool("c2", "no such file")
        },
        Message::assistant("One file."),
        Message::user("Open lib.rs"),
        assistant(vec![call("c3", "src/lib.rs")]),
        Message::tool("c3", "mod a;"),
        Message::assistant("It declares one module."),
        Message::user("Thanks"),
    ]
}

/// Each request the path makes: every prefix that ends on a user message or
/// the last result of a turn's tool calls.
pub fn requests(path: &[Message], call: &ModelCall) -> Vec<Vec<u8>> {
    (1..=path.len())
        .filter(|&end| path[end - 1].role != Role::Assistant)
        .filter_map(|end| render(&path[..end], call).ok())
        .collect()
}

/// A stream of SSE data lines.
pub fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n")).collect()
}

/// Reads a whole stream, as the executor will line by line.
pub fn parse(provider: Provider, stream: &str) -> Result<(Vec<Delta>, Reply), Error> {
    let mut parser = Parser::new(provider);
    let mut deltas = Vec::new();
    for line in stream.lines() {
        deltas.extend(parser.line(line)?);
    }
    Ok((deltas, parser.finish()?))
}

/// `later` holds everything `earlier` did, unchanged and in order, once
/// cache breakpoints are taken out: as JSON, and as bytes.
pub fn assert_extends(later: &[u8], earlier: &[u8]) {
    let parse = |bytes: &[u8]| {
        let mut value = serde_json::from_slice(bytes).unwrap();
        strip(&mut value);
        value
    };
    assert!(
        extends(&parse(later), &parse(earlier)),
        "{}\ndoes not extend\n{}",
        text(later),
        text(earlier)
    );
    let later = text(later).replace(BREAKPOINT, "");
    let earlier = text(earlier).replace(BREAKPOINT, "");
    assert!(later.starts_with(earlier.trim_end_matches([']', '}'])));
}

const BREAKPOINT: &str = r#""cache_control":{"type":"ephemeral"},"#;

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn strip(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            map.values_mut().for_each(strip);
        }
        Value::Array(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}

/// Equal, except that an array may run on past its end and its last item
/// may itself run on.
fn extends(later: &Value, earlier: &Value) -> bool {
    match (later, earlier) {
        (Value::Array(later), Value::Array(earlier)) => match earlier.split_last() {
            None => true,
            Some((last, rest)) => {
                later.len() >= earlier.len()
                    && later[..rest.len()] == *rest
                    && extends(&later[rest.len()], last)
            }
        },
        (Value::Object(later), Value::Object(earlier)) => {
            later.len() == earlier.len()
                && earlier
                    .iter()
                    .all(|(key, value)| later.get(key).is_some_and(|l| extends(l, value)))
        }
        _ => later == earlier,
    }
}
