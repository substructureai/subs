use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum Error {
    #[error("tool call {0} has no result")]
    Unanswered(String),
    #[error("tool result {0} answers no call")]
    Unasked(String),
    #[error("stream: {0}")]
    Stream(String),
    /// The provider is busy for now.
    #[error("overloaded: {0}")]
    Overloaded(String),
    #[error("the stream ended before the message did")]
    Unfinished,
    #[error("{connection}: {reason}")]
    Connection { connection: String, reason: String },
    #[error("{first} and {second} both offer tool {tool}")]
    SameTool {
        tool: String,
        first: String,
        second: String,
    },
}
