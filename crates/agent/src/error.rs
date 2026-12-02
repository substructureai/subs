use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum Error {
    #[error("tool call {0} has no result")]
    Unanswered(String),
    #[error("tool result {0} answers no call")]
    Unasked(String),
    #[error("a model can't be sent {0}")]
    Unsendable(String),
    #[error("an Anthropic request needs max_tokens: set the agent's, or the model's max_output")]
    NoMaxTokens,
    #[error("blob {0} is not stored")]
    Unstored(String),
    #[error("stream: {0}")]
    Stream(String),
    /// The provider is busy for now.
    #[error("overloaded: {0}")]
    Overloaded(String),
    #[error("the stream ended before the message did")]
    Unfinished,
}

pub fn say(error: impl std::fmt::Display) -> String {
    error.to_string()
}
