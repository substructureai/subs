use serde::Deserialize;

use crate::error::say;
use crate::{Actions, Message, ModelCall, Part, Role, Turn};

/// What the default worker asks a summary for.
pub const SUMMARISE: &str = "Summarise this conversation so far, so that the work can go on \
    from your summary alone. Give the current goal, the decisions made, the state of the work, \
    the files and attachments that matter by name, and what comes next. Write only the summary.";

/// The messages a branch whose `path` is summarised in `summary` starts
/// again from: `summary` with every file on `path` after it, once, as it
/// was; and a copy of the path's last message if it is a user's, which
/// keeps its own files. A last tool result is left out: the summary
/// covers it.
pub fn compacted(mut summary: Message, path: &[Message]) -> (Message, Option<Message>) {
    let last = path.last().filter(|message| message.role == Role::User);
    let hash = |part: &Part| match part {
        Part::Blob { hash, .. } => Some(hash.clone()),
        _ => None,
    };
    let mut kept: Vec<String> = last
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(hash)
        .collect();
    for part in path.iter().flat_map(|message| &message.content) {
        if let Some(hash) = hash(part)
            && !kept.contains(&hash)
        {
            kept.push(hash);
            summary.content.push(part.clone());
        }
    }
    (summary, last.cloned())
}

/// The decision of a request for a summary, as [`Actions::compact`] makes
/// one: appends its task and asks the model once with its call, then
/// finishes with the answer, whose tool calls are not run, or fails with
/// why.
pub fn summarise(turn: &Turn) -> Actions {
    let mut actions = Actions::new(turn);
    let Some(request) = &turn.request else {
        return actions;
    };
    if !turn.model_asked() {
        let call = ModelCall::deserialize(&request["call"]).map_err(say);
        let task = request["task"].as_str().ok_or("a summary's task is text");
        match (call, task) {
            (Ok(call), Ok(task)) => {
                actions.append(&Message::user(task));
                actions.ask_model(&call);
            }
            (Err(reason), _) => actions.fail(reason),
            (_, Err(reason)) => actions.fail(reason),
        }
    }
    for closed in &turn.closed {
        match closed.answer() {
            Some(Ok(answer)) => actions.finish(answer),
            Some(Err(reason)) => actions.fail(reason),
            None => {}
        }
    }
    actions
}
