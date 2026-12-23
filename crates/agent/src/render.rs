use crate::profile::provider;
use crate::{
    Config, Contents, Error, Llm, Message, ModelCall, Part, Provider, Role, anthropic, openai,
};

/// What a request is rendered for, besides its call and config.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub provider: Provider,
    /// The config's [`Config::binding`]. Reasoning made under another is
    /// left out.
    pub binding: String,
    /// Reasoning bound to another prefix is dropped, not refused, under
    /// Anthropic's `BINDING_BETA`.
    pub drop_block: bool,
}

impl Target {
    /// A call on `llm` with `config`. It drops reasoning with adaptive
    /// thinking on Anthropic's own API.
    pub fn new(llm: &Llm, config: &Config) -> Result<Self, String> {
        Ok(Self {
            provider: llm.provider,
            binding: config.binding()?,
            drop_block: llm.provider == Provider::Anthropic
                && config.effort.is_some()
                && provider(llm.url()) == Some("anthropic"),
        })
    }
}

/// The request body of `target`'s provider for `call` with `config` from
/// `path`, streaming. `contents` holds the bytes of the path's
/// blobs, by hash.
pub fn render(
    path: &[Message],
    call: &ModelCall,
    config: &Config,
    target: &Target,
    contents: &Contents,
) -> Result<Vec<u8>, Error> {
    check(path)?;
    let system = path.iter().any(|message| message.role == Role::System);
    if system && config.limits.system_messages == Some(false) {
        let model = &config.model;
        return Err(Error::Failed(format!("{model} takes no system messages")));
    }
    match target.provider {
        Provider::Anthropic => anthropic::render(path, call, config, target, contents),
        Provider::Openai => openai::render(path, call, config, contents),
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
        open = message.content.iter().filter_map(call_id).collect();
    }
    unanswered(&open)
}

fn call_id(part: &Part) -> Option<&str> {
    match part {
        Part::ToolCall { id, .. } => Some(id.as_str()),
        _ => None,
    }
}

fn unanswered(open: &[&str]) -> Result<(), Error> {
    match open.first() {
        Some(id) => Err(Error::Failed(format!("tool call {id} has no result"))),
        None => Ok(()),
    }
}
