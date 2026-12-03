use crate::profile::provider;
use crate::{
    Contents, Error, Llm, Message, ModelCall, Profile, Provider, Role, Settings, anthropic, openai,
};

/// What a request is rendered for, besides its call and settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub provider: Provider,
    /// The settings' [`Settings::binding`]. Reasoning made under another
    /// is left out.
    pub binding: String,
    /// The model takes `system` messages.
    pub system_messages: bool,
    /// Reasoning bound to another prefix is dropped, not refused, under
    /// Anthropic's `BINDING_BETA`.
    pub drop_block: bool,
}

impl Target {
    /// A call on `llm` of a model with `profile`, with `settings`, whose
    /// binding is `binding`. It drops reasoning with adaptive thinking on
    /// Anthropic's own API.
    pub fn new(llm: &Llm, profile: &Profile, settings: &Settings, binding: String) -> Self {
        Self {
            provider: llm.provider,
            binding,
            system_messages: profile.system_messages != Some(false),
            drop_block: llm.provider == Provider::Anthropic
                && settings.effort.is_some()
                && provider(llm.url()) == Some("anthropic"),
        }
    }
}

/// The request body of `target`'s provider for `call` with `settings`
/// from `path`, streaming. `contents` holds the bytes of the path's
/// blobs, by hash.
pub fn render(
    path: &[Message],
    call: &ModelCall,
    settings: &Settings,
    target: &Target,
    contents: &Contents,
) -> Result<Vec<u8>, Error> {
    check(path)?;
    if !target.system_messages && path.iter().any(|message| message.role == Role::System) {
        let model = &call.model;
        return Err(Error::Failed(format!("{model} takes no system messages")));
    }
    match target.provider {
        Provider::Anthropic => anthropic::render(path, call, settings, target, contents),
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
