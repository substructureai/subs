use crate::{Message, Part, Role};

/// What the default worker asks a summary for.
pub const SUMMARISE: &str = "Summarise this conversation so far, so that the work can go on \
    from your summary alone. Give the current goal, the decisions made, the state of the work, \
    the files and attachments that matter by name, and what comes next. Write only the summary.";

/// The messages a branch whose `path` is summarised in `summary` starts
/// again from: `summary` with every file on `path` after it, once, as it
/// was, text kept in a blob as a `text/plain` file; and a copy of the
/// path's last message if it is a user's, a background subagent's answer
/// included, which keeps its own files. A last tool result is left out:
/// the summary covers it.
pub fn compacted(mut summary: Message, path: &[Message]) -> (Message, Option<Message>) {
    let last = path.last();
    let last = last.filter(|message| message.role == Role::User);
    let hash = |part: &Part| part.blob().cloned();
    let mut kept: Vec<String> = last
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(hash)
        .collect();
    for part in path.iter().flat_map(|message| &message.content) {
        let Some(hash) = hash(part).filter(|hash| !kept.contains(hash)) else {
            continue;
        };
        kept.push(hash.clone());
        summary.content.push(match part {
            Part::Text { size, shown, .. } => Part::Blob {
                hash,
                size: *size,
                mime: "text/plain".into(),
                name: None,
                shown: *shown,
            },
            part => part.clone(),
        });
    }
    (summary, last.cloned())
}
