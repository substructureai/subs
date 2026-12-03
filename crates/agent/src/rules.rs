use serde::Deserialize;
use serde_json::json;
use substructure::{Action, Outcome};

use crate::error::say;
use crate::{Agent, Closed, FILES, File, Input, Kind, Message, Part, Profile, SubagentTools};

/// The most lines one `read_attachment` reads.
const LINES: u64 = 2000;

/// The default worker's rules for what a model sees.
pub struct Rules {
    /// The model's profile. An image or PDF is shown if the model takes it,
    /// its base64 is within the model's `max_image` or `max_pdf`, and the
    /// base64 shown on the branch stays within 80% of its `max_request`,
    /// leaving room for text.
    pub profile: Profile,
    /// The largest text file sent whole, in bytes; none sends any whole.
    /// A larger one is named, and read with `read_attachment`.
    pub text: Option<u64>,
    /// Subagents are offered on a branch less deep than this. A branch
    /// asked from outside is at depth 0, and a subagent one below its
    /// caller.
    pub max_depth: u64,
    pub subagent_tools: SubagentTools,
}

/// The default worker's settings: `[agent.NAME.default]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerSettings {
    max_inline: Option<u64>,
    max_depth: Option<u64>,
    #[serde(default)]
    subagent_tools: SubagentTools,
}

impl Rules {
    /// The rules for `agent` on its model, `profile`. Text is sent whole up
    /// to `max_inline`, by default a tenth of the model's context at about
    /// 4 bytes a token. `max_depth` is 2 unless given.
    pub fn of(profile: &Profile, agent: &Agent) -> Result<Self, String> {
        let settings = agent.workers.get("default").cloned();
        let settings = serde_json::from_value(settings.unwrap_or(json!({})));
        let WorkerSettings {
            max_inline,
            max_depth,
            subagent_tools,
        } = settings.map_err(|e| format!("[default] {}", say(e)))?;
        let tenth = profile.context.map(|tokens| tokens / 10 * 4);
        Ok(Self {
            profile: profile.clone(),
            text: max_inline.or(tenth),
            max_depth: max_depth.unwrap_or(2),
            subagent_tools,
        })
    }

    /// None to show `file` whole, adding its base64 to `shown`, the bytes
    /// the branch's path has shown; otherwise the text that names it.
    pub fn not_shown(&self, file: &File, shown: &mut u64) -> Option<String> {
        let size = file.bytes.len() as u64;
        let base64 = size.div_ceil(3) * 4;
        let total = shown.saturating_add(base64);
        let room = self.profile.max_request.map(|max| max / 5 * 4);
        let fits = |input, max: Option<u64>| {
            self.profile.takes(input)
                && max.is_none_or(|max| base64 <= max)
                && room.is_none_or(|room| total <= room)
                && file.looks_right()
        };
        let name = file
            .name
            .map_or("A file".into(), |name| format!("File {name}"));
        let (mime, hash) = (file.mime, file.hash);
        let fits = match Kind::of(file.mime) {
            _ if size == 0 => return Some(format!("{name} ({mime}) is empty.")),
            Some(Kind::Text) if self.text.is_none_or(|max| size <= max) => return None,
            Some(Kind::Text) => {
                return Some(format!(
                    "{name} ({mime}, {size} bytes) is not shown. Read it with read_attachment, blob {hash}."
                ));
            }
            Some(Kind::Image) => fits(Input::Image, self.profile.max_image),
            Some(Kind::Pdf) => fits(Input::Pdf, self.profile.max_pdf),
            None => false,
        };
        if !fits {
            return Some(format!("{name} ({mime}, {size} bytes) is not shown."));
        }
        *shown = total;
        None
    }

    /// Sets each `read_attachment` call's lines in `actions`, at most
    /// 2000 of them. The model's answer keeps what it asked for.
    pub fn clamp(&self, actions: &mut [Action]) {
        for action in actions {
            if let Action::Call(call) = action
                && call.kind == FILES
                && call.body["name"] == "read_attachment"
                && call.body["arguments"].is_object()
            {
                let arguments = &mut call.body["arguments"];
                let line = |key: &str| arguments[key].as_u64();
                let start = line("start_line").unwrap_or(1).max(1);
                let most = start.saturating_add(LINES - 1);
                let end = line("end_line").map_or(most, |end| end.min(most));
                arguments["start_line"] = json!(start);
                arguments["end_line"] = json!(end);
            }
        }
    }
}

/// `closed` is a `read_attachment` call.
pub fn reads_attachment(closed: &Closed) -> bool {
    closed.call.kind == FILES && closed.body["name"] == "read_attachment"
}

/// `closed`'s tool result, with which lines `read_attachment` read after
/// them unless they are all.
pub fn tool_result(closed: &Closed) -> Option<Message> {
    let mut result = closed.tool_result()?;
    let read = reads_attachment(closed) && closed.outcome == Outcome::Ok;
    if let Some(range) = closed.attributes.as_ref().filter(|_| read) {
        let line = |key: &str| range[key].as_u64().unwrap_or_default();
        let (from, to, total) = (line("from"), line("to"), line("total"));
        if (from, to) != (1, total) {
            let lines = format!("[lines {from}-{to} of {total}]");
            result.content.push(Part::text(lines));
        }
    }
    Some(result)
}
