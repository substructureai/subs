use substructure::{CallId, Close, Outcome};
use substructure_host::{BlobError, Blobs};

use crate::Part;
use crate::error::say;

/// Closes call `id` with `parts`. The text of a text part over
/// `max_text_part` bytes is kept in `tenant`'s blobs, so the log holds its
/// hash. The call fails if one can't be stored.
pub async fn close_with_parts(
    blobs: &dyn Blobs,
    tenant: &str,
    max_text_part: u64,
    id: CallId,
    outcome: Outcome,
    parts: Vec<Part>,
) -> Close {
    let kept = keep(blobs, tenant, max_text_part, parts).await.map_err(say);
    match kept.and_then(|parts| serde_json::to_value(parts).map_err(say)) {
        Ok(body) => Close {
            body: Some(body),
            ..Close::new(id, outcome)
        },
        Err(reason) => Close::failed(id, reason, None),
    }
}

async fn keep(
    blobs: &dyn Blobs,
    tenant: &str,
    max: u64,
    parts: Vec<Part>,
) -> Result<Vec<Part>, BlobError> {
    let mut kept = Vec::with_capacity(parts.len());
    for part in parts {
        kept.push(match part {
            Part::Text {
                text,
                blob: None,
                shown,
                ..
            } if text.len() as u64 > max => {
                let blob = blobs.put(tenant, text.into_bytes()).await?;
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
