use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum Error {
    #[error("tool call {0} has no result")]
    Unanswered(String),
    #[error("tool result {0} answers no call")]
    Unasked(String),
    #[error("stream: {0}")]
    Stream(String),
    #[error("the stream ended before the message did")]
    Unfinished,
}
