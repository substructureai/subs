use crate::{
    Contents, Error, Message, ModelCall, Part, Provider, Role, Settings, anthropic, openai,
};

/// `provider`'s request body for `call` with `settings` from `path`,
/// streaming. `contents` holds the bytes of the path's blobs, by hash.
pub fn render(
    path: &[Message],
    call: &ModelCall,
    settings: &Settings,
    provider: Provider,
    contents: &Contents,
) -> Result<Vec<u8>, Error> {
    check(path)?;
    match provider {
        Provider::Anthropic => anthropic::render(path, call, settings, contents),
        Provider::Openai => openai::render(path, call, settings, contents),
    }
}

/// Every tool call is answered before any other message follows it.
fn check(path: &[Message]) -> Result<(), Error> {
    let mut open: Vec<&str> = Vec::new();
    for message in path {
        if message.role == Role::Tool {
            let id = message.tool_call_id.as_deref().unwrap_or_default();
            let at = open.iter().position(|o| *o == id);
            open.remove(at.ok_or_else(|| Error::Unasked(id.to_string()))?);
            continue;
        }
        if let Some(id) = open.first() {
            return Err(Error::Unanswered(id.to_string()));
        }
        open = message
            .content
            .iter()
            .filter_map(|part| match part {
                Part::ToolCall { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
    }
    match open.first() {
        Some(id) => Err(Error::Unanswered(id.to_string())),
        None => Ok(()),
    }
}
