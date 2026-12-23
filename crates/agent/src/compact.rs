use crate::{Message, Part, Role};

/// The messages a branch whose `path` is summarised in `summary` starts
/// again from: the latest of the user's own, up to `room` bytes of text and
/// without their files; `summary`; and a copy of the path's last message if
/// it is a user's, a background subagent's answer included. A last tool
/// result is left out: the summary covers it.
pub fn compacted(summary: Message, path: &[Message], room: u64) -> Vec<Message> {
    let last = path.last().filter(|message| message.role == Role::User);
    let before = &path[..path.len() - usize::from(last.is_some())];
    let own = |message: &&Message| {
        message.role == Role::User && !message.note && message.call_id.is_none()
    };
    let mut left = room;
    let mut messages: Vec<Message> = before
        .iter()
        .rev()
        .filter(own)
        .map_while(|message| {
            let message = words(message);
            left = left.checked_sub(message.content.iter().map(size).sum())?;
            Some(message)
        })
        .filter(|message| !message.content.is_empty())
        .collect();
    messages.reverse();
    messages.push(summary);
    messages.extend(last.cloned());
    messages
}

/// `message` without its files.
fn words(message: &Message) -> Message {
    let texts = message.content.iter();
    let texts = texts.filter(|part| matches!(part, Part::Text { .. }));
    Message {
        content: texts.cloned().collect(),
        ..message.clone()
    }
}

fn size(part: &Part) -> u64 {
    match part {
        Part::Text { text, size, .. } => (text.len() as u64).max(*size),
        _ => 0,
    }
}
