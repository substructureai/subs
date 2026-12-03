use crate::{
    Contents, Error, Llm, Message, ModelCall, Provider, Role, Settings, anthropic, openai,
};

/// The request body of `llm`'s provider for `call` with `settings` from
/// `path`, streaming. `contents` holds the bytes of the path's blobs, by
/// hash.
pub fn render(
    path: &[Message],
    call: &ModelCall,
    settings: &Settings,
    llm: &Llm,
    contents: &Contents,
) -> Result<Vec<u8>, Error> {
    check(path)?;
    match llm.provider {
        Provider::Anthropic => anthropic::render(path, call, settings, llm, contents),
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
            let unasked = || Error::Failed(format!("tool result {id} answers no call"));
            open.remove(at.ok_or_else(unasked)?);
            continue;
        }
        unanswered(&open)?;
        open = message
            .tool_calls()
            .into_iter()
            .map(|(id, ..)| id)
            .collect();
    }
    unanswered(&open)
}

fn unanswered(open: &[&str]) -> Result<(), Error> {
    match open.first() {
        Some(id) => Err(Error::Failed(format!("tool call {id} has no result"))),
        None => Ok(()),
    }
}
