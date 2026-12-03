use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum Error {
    /// A request that can't be made, such as one with a tool call and no
    /// result, or a reply that can't be read.
    #[error("{0}")]
    Failed(String),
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
