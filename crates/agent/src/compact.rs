use serde::Deserialize;

use crate::error::say;
use crate::{Actions, Message, ModelCall, Part, Role, Turn, said};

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
    let hash = |part: &Part| match part {
        Part::Blob { hash, .. }
        | Part::Text {
            blob: Some(hash), ..
        } => Some(hash.clone()),
        _ => None,
    };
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

/// The decision of a request for a summary, as [`Actions::compact`] makes
/// one: appends its task and asks the model once with its call, then
/// finishes with the answer, whose tool calls are not run. It fails with
/// why if the call fails, or its answer has no text or did not end as
/// the model meant it to.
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
                let asked = actions.append(&Message::user(task));
                if let Err(reason) = asked.and_then(|()| actions.ask_model(&call)) {
                    actions.fail(reason);
                }
            }
            (Err(reason), _) => actions.fail(reason),
            (_, Err(reason)) => actions.fail(reason),
        }
    }
    for closed in &turn.closed {
        let stop = closed.attributes.as_ref().map(|counts| &counts["stop"]);
        match closed.answer() {
            Some(Ok(_)) if stop.is_none_or(|stop| stop != "end") => {
                let stop = stop.and_then(|stop| stop.as_str()).unwrap_or("unknown");
                actions.fail(format!("the summary stopped early, for {stop}"))
            }
            Some(Ok(_)) if said(&closed.result).trim().is_empty() => {
                actions.fail("the summary has no text")
            }
            Some(Ok(answer)) => {
                if let Err(reason) = actions.finish(answer) {
                    actions.fail(reason);
                }
            }
            Some(Err(reason)) => actions.fail(reason),
            None => {}
        }
    }
    actions
}
