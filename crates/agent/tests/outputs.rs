mod support;

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use substructure::{CallId, Outcome};
use substructure_agent::{Contents, Message, Part, Provider, close_with_parts};
use substructure_host::{Blob, BlobError, Blobs};
use support::*;

/// One tenant's blobs, in memory.
#[derive(Default)]
struct Memory(Mutex<HashMap<String, Vec<u8>>>);

#[async_trait]
impl Blobs for Memory {
    async fn put(&self, _: &str, bytes: Vec<u8>) -> Result<Blob, BlobError> {
        let blob = Blob::new(&bytes);
        self.0.lock().unwrap().insert(blob.hash.clone(), bytes);
        Ok(blob)
    }

    async fn get(&self, _: &str, hash: &str) -> Result<Option<Vec<u8>>, BlobError> {
        Ok(self.0.lock().unwrap().get(hash).cloned())
    }
}

/// What a turn whose tool answered `text` sends the model, with tool
/// output over `max_text_part` bytes kept in blobs.
async fn sent(text: &str, max_text_part: u64) -> Vec<u8> {
    let blobs = Memory::default();
    let parts = vec![Part::text(text)];
    let id = CallId::from("c");
    let close = close_with_parts(&blobs, "tenant", max_text_part, id, Outcome::Ok, parts).await;
    let content: Vec<Part> = serde_json::from_value(close.body.unwrap()).unwrap();
    let mut contents = Contents::new();
    for part in &content {
        if let Part::Text {
            blob: Some(hash), ..
        } = part
        {
            let bytes = blobs.get("tenant", hash).await.unwrap().unwrap();
            contents.insert(hash.clone(), bytes);
        }
    }
    let path = [
        Message::user("Run it."),
        assistant(vec![Part::ToolCall {
            id: "t".into(),
            name: "run".into(),
            arguments: "{}".into(),
        }]),
        Message {
            content,
            ..Message::tool("t", "")
        },
    ];
    let provider = Provider::Anthropic;
    rendered(provider, &path, &config(provider), &contents).unwrap()
}

#[tokio::test]
async fn max_text_part_does_not_change_what_the_model_sees() {
    let text = "a tool's output, forty bytes or so long.";
    assert_eq!(sent(text, 16 * 1024).await, sent(text, 8).await);
}
