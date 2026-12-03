use serde::{Deserialize, Serialize};
use serde_json::json;
use substructure::{Action, Outcome};

use crate::error::say;
use crate::{
    Agent, Closed, Config, FILES, File, Input, Kind, Message, Part, Profile, SubagentTools,
};

/// The most lines one `read_attachment` reads.
const LINES: u64 = 2000;

/// The default worker's rules, kept in a path's config.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    /// The largest text file sent whole, in bytes; none sends any whole.
    /// A larger one is named, and read with `read_attachment`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_inline: Option<u64>,
    /// Subagents are offered on a path less deep than this. A request from
    /// outside is at depth 0, and a subagent's one below its caller's.
    pub max_depth: u64,
    pub subagent_tools: SubagentTools,
    /// The share of the model's context a model call may use before the
    /// path is compacted: above 0 and at most 1.
    pub compact_at: f64,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            max_inline: None,
            max_depth: 2,
            subagent_tools: SubagentTools::default(),
            compact_at: 0.8,
        }
    }
}

/// The default worker's settings: `[agent.NAME.default]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerSettings {
    max_inline: Option<u64>,
    max_depth: Option<u64>,
    #[serde(default)]
    subagent_tools: SubagentTools,
    compact_at: Option<f64>,
}

impl Rules {
    /// The rules for `agent` on a model of `profile`. Text is sent whole up
    /// to `max_inline`, by default a tenth of the model's context at about
    /// 4 bytes a token. `max_depth` is 2 and `compact_at` 0.8 unless given.
    pub fn of(profile: &Profile, agent: &Agent) -> Result<Self, String> {
        let settings = agent.workers.get("default").cloned();
        let settings = serde_json::from_value(settings.unwrap_or(json!({})));
        let WorkerSettings {
            max_inline,
            max_depth,
            subagent_tools,
            compact_at,
        } = settings.map_err(|e| format!("[default] {}", say(e)))?;
        let compact_at = compact_at.unwrap_or(0.8);
        if !(compact_at > 0.0 && compact_at <= 1.0) {
            let range = "a share of the context, above 0 and at most 1";
            return Err(format!("[default] compact_at is {range}, not {compact_at}"));
        }
        let tenth = profile.context.map(|tokens| tokens / 10 * 4);
        Ok(Self {
            max_inline: max_inline.or(tenth),
            max_depth: max_depth.unwrap_or(2),
            subagent_tools,
            compact_at,
        })
    }
}

impl Config {
    /// The path is compacted after a model call that used `used` tokens:
    /// more than `rules.compact_at` of the model's context. If the first call
    /// after its last compaction used `first`, and that was more too, only
    /// once it has grown by a quarter of the context since. Never with no
    /// context known.
    pub fn compacts(&self, used: u64, first: Option<u64>) -> bool {
        let Some(context) = self.limits.context else {
            return false;
        };
        let over = |used: u64| used as f64 > self.rules.compact_at * context as f64;
        let grown =
            first.is_none_or(|first| !over(first) || used >= first.saturating_add(context / 4));
        over(used) && grown
    }

    /// The text that names `file`, not shown, and says how to read it if
    /// it is text and `read_attachment` is offered.
    pub fn name(&self, file: &File) -> String {
        let size = file.bytes.len();
        let name = file
            .name
            .map_or("A file".into(), |name| format!("File {name}"));
        let (mime, hash) = (file.mime, file.hash);
        let text = Kind::of(mime) == Some(Kind::Text) && self.rules.max_inline.is_some();
        match size {
            0 => format!("{name} ({mime}) is empty."),
            _ if text => format!(
                "{name} ({mime}, {size} bytes) is not shown. Read it with read_attachment, blob {hash}."
            ),
            _ => format!("{name} ({mime}, {size} bytes) is not shown."),
        }
    }

    /// None to show `file` whole, adding its base64 to `shown`, the bytes
    /// the path has shown; otherwise the text that names it.
    pub fn not_shown(&self, file: &File, shown: &mut u64) -> Option<String> {
        let size = file.bytes.len() as u64;
        let base64 = size.div_ceil(3) * 4;
        let total = shown.saturating_add(base64);
        let room = self.limits.max_request.map(|max| max / 5 * 4);
        let fits = |input, max: Option<u64>| {
            self.limits.takes(input)
                && max.is_none_or(|max| base64 <= max)
                && room.is_none_or(|room| total <= room)
                && file.looks_right()
        };
        let fits = match Kind::of(file.mime) {
            _ if size == 0 => return Some(self.name(file)),
            Some(Kind::Text) if self.rules.max_inline.is_none_or(|max| size <= max) => return None,
            Some(Kind::Text) => false,
            Some(Kind::Image) => fits(Input::Image, self.limits.max_image),
            Some(Kind::Pdf) => fits(Input::Pdf, self.limits.max_pdf),
            None => false,
        };
        if !fits {
            return Some(self.name(file));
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
