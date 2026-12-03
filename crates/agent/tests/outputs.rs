mod support;

use actor_host::Blobs;
use serde_json::json;
use substructure::{CallId, Outcome};
use substructure_agent::{Contents, Llm, Message, Part, Provider, close_with_parts, render};
use support::*;

/// What a turn whose tool answered `text` sends the model, with tool
/// output over `max_text_part` bytes kept in blobs.
async fn sent(text: &str, max_text_part: u64) -> Vec<u8> {
    let blobs = Memory::default();
    let parts = vec![Part::text(text)];
    let id = CallId::from("c");
    let close = close_with_parts(&blobs, max_text_part, id, Outcome::Ok, parts).await;
    let content: Vec<Part> = serde_json::from_value(close.body.unwrap()).unwrap();
    let mut contents = Contents::new();
    for part in &content {
        if let Part::Text {
            blob: Some(hash), ..
        } = part
        {
            contents.insert(hash.clone(), blobs.get(hash).await.unwrap().unwrap());
        }
    }
    let path = [
        Message::user("Run it."),
        assistant(vec![Part::ToolCall {
            id: "t".into(),
            name: "run".into(),
            arguments: json!({}),
        }]),
        Message {
            content,
            ..Message::tool("t", "")
        },
    ];
    let call = model_call(Provider::Anthropic);
    let settings = settings(Provider::Anthropic);
    render(
        &path,
        &call,
        &settings,
        &Llm::new(Provider::Anthropic),
        &contents,
    )
    .unwrap()
}

#[tokio::test]
async fn max_text_part_does_not_change_what_the_model_sees() {
    let text = "a tool's output, forty bytes or so long.";
    assert_eq!(sent(text, 16 * 1024).await, sent(text, 8).await);
}
