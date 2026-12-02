use actor_host::{BlobError, Blobs};
use serde_json::json;
use substructure::{CallId, Close, Outcome};

use crate::Part;
use crate::error::say;

/// Closes call `id` with `parts`. The text of a text part over
/// `max_text_part` bytes is kept in `blobs`, so the log holds its hash.
/// The call fails if one can't be stored.
pub async fn close_with_parts(
    blobs: &dyn Blobs,
    max_text_part: u64,
    id: CallId,
    outcome: Outcome,
    parts: Vec<Part>,
) -> Close {
    let (outcome, body) = match keep(blobs, max_text_part, parts).await {
        Ok(parts) => (outcome, json!(parts)),
        Err(error) => (Outcome::Error, json!(say(error))),
    };
    Close {
        body: Some(body),
        ..Close::new(id, outcome)
    }
}

async fn keep(blobs: &dyn Blobs, max: u64, parts: Vec<Part>) -> Result<Vec<Part>, BlobError> {
    let mut kept = Vec::with_capacity(parts.len());
    for part in parts {
        kept.push(match part {
            Part::Text {
                text,
                blob: None,
                shown,
                ..
            } if text.len() as u64 > max => {
                let blob = blobs.put(text.into_bytes()).await?;
                Part::Text {
                    text: String::new(),
                    blob: Some(blob.hash),
                    size: blob.size,
                    shown,
                }
            }
            part => part,
        });
    }
    Ok(kept)
}
