use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{Action, Outcome};

use crate::error::say;
use crate::{Agent, Closed, FILES, File, Input, Kind, Message, Part, Profile};

/// The default worker's rules for what a model sees.
pub struct Rules {
    /// The model's profile. An image or PDF is sent whole if the model takes it
    /// and it is within the model's `max_image` or `max_pdf`, or else its
    /// `max_request`.
    pub profile: Profile,
    /// The largest text file sent whole, in bytes; none sends any whole.
    /// A larger one is named, and read with `read_attachment`.
    pub text: Option<u64>,
    /// The most lines one `read_attachment` reads.
    pub lines: u64,
}

/// The default worker's settings: `[agent.NAME.default]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerSettings {
    max_inline: Option<u64>,
}

impl Rules {
    /// The rules for `agent` on its model, `profile`. Text is sent whole
    /// up to `max_inline`, by default a tenth of the model's context at
    /// about 4 bytes a token.
    pub fn of(profile: &Profile, agent: &Agent) -> Result<Self, String> {
        let settings = agent.workers.get("default").cloned();
        let settings = serde_json::from_value(settings.unwrap_or(json!({})));
        let WorkerSettings { max_inline } =
            settings.map_err(|e| format!("[default] {}", say(e)))?;
        let tenth = profile.context.map(|tokens| tokens / 10 * 4);
        Ok(Self {
            profile: profile.clone(),
            text: max_inline.or(tenth),
            lines: 2000,
        })
    }

    /// None to show `file` whole; otherwise the text that names it.
    pub fn not_shown(&self, file: &File) -> Option<String> {
        let size = file.bytes.len() as u64;
        let fits = |input, max: Option<u64>| {
            let max = max.or(self.profile.max_request);
            self.profile.takes(input) && max.is_none_or(|max| size <= max) && file.looks_right()
        };
        let shown = size > 0
            && match file.kind() {
                Some(Kind::Image) => fits(Input::Image, self.profile.max_image),
                Some(Kind::Pdf) => fits(Input::Pdf, self.profile.max_pdf),
                Some(Kind::Text) => self.text.is_none_or(|max| size <= max),
                None => false,
            };
        let (name, mime, hash) = (file.name.unwrap_or(file.hash), file.mime, file.hash);
        match file.kind() {
            _ if shown => None,
            _ if size == 0 => Some(format!("File {name} ({mime}) is empty.")),
            Some(Kind::Text) => Some(format!(
                "File {name} ({mime}, {size} bytes) is not shown. Read it with read_attachment, blob {hash}."
            )),
            _ => Some(format!("File {name} ({mime}, {size} bytes) is not shown.")),
        }
    }

    /// Sets each `read_attachment` call's lines in `actions`, at most
    /// `lines` of them. The model's answer keeps what it asked for.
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
                let most = start + self.lines - 1;
                let end = line("end_line").map_or(most, |end| end.min(most));
                arguments["start_line"] = json!(start);
                arguments["end_line"] = json!(end);
            }
        }
    }

    /// `closed`'s tool result, with which lines `read_attachment` read
    /// after them unless they are all.
    pub fn tool_result(&self, closed: &Closed) -> Option<Message> {
        let mut result = closed.tool_result()?;
        let range = closed.attributes.as_ref().filter(|_| reads(closed));
        if let Some(range) = range.and_then(lines) {
            result.content.push(Part::text(range));
        }
        Some(result)
    }
}

fn reads(closed: &Closed) -> bool {
    closed.call.kind == FILES
        && closed.body["name"] == "read_attachment"
        && closed.outcome == Outcome::Ok
}

/// `{from, to, total}` as text, unless it is the whole file.
fn lines(range: &Value) -> Option<String> {
    let (from, to, total) = (
        range["from"].as_u64()?,
        range["to"].as_u64()?,
        range["total"].as_u64()?,
    );
    ((from, to) != (1, total)).then(|| format!("[lines {from}-{to} of {total}]"))
}
