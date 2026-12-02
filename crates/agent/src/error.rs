use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum Error {
    /// A tool call with no result, or a result with no call.
    #[error("{0}")]
    Unmatched(String),
    /// A file a model can't be sent, or one not stored.
    #[error("{0}")]
    Unsendable(String),
    #[error("stream: {0}")]
    Stream(String),
    /// The reply was cut short, by an overloaded provider or the stream
    /// ending, and may finish if asked again.
    #[error("{0}")]
    Unfinished(String),
}

pub fn say(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub fn ended() -> Error {
    Error::Unfinished("the stream ended before the message did".into())
}
