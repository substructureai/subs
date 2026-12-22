use crate::{Message, Role};

/// The messages a branch whose `path` is summarised in `summary` starts
/// again from: `summary`, and a copy of the path's last message if it is a
/// user's, a background subagent's answer included. A last tool result is
/// left out: the summary covers it.
pub fn compacted(summary: Message, path: &[Message]) -> (Message, Option<Message>) {
    let last = path.last();
    let last = last.filter(|message| message.role == Role::User);
    (summary, last.cloned())
}
