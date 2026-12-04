use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{Action, Node, NodeId, Outcome};

use crate::config;
use crate::error::say;
use crate::{Closed, Config, FILES, File, Input, Kind, Message, Part, Profile};

/// The most lines one `read_attachment` reads.
const LINES: u64 = 2000;

/// The default worker's settings: `[agent.NAME.default]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerSettings {
    max_inline: Option<u64>,
    max_depth: Option<u64>,
    compact_at: Option<f64>,
}

/// The default worker's `max_inline`, `max_depth` and `compact_at`, as
/// `workers` sets them, on a model of `limits`. Text is sent whole up to
/// `max_inline`, by default a tenth of the model's context at about 4
/// bytes a token.
pub fn rules(
    workers: &BTreeMap<String, Value>,
    limits: &Profile,
) -> Result<(Option<u64>, u64, f64), String> {
    let settings = workers.get("default").map(WorkerSettings::deserialize);
    let settings = settings.transpose();
    let WorkerSettings {
        max_inline,
        max_depth,
        compact_at,
    } = settings
        .map_err(|e| format!("[default] {}", say(e)))?
        .unwrap_or_default();
    let compact_at = compact_at.unwrap_or(config::compact_at());
    if !(compact_at > 0.0 && compact_at <= 1.0) {
        let range = "a share of the context, above 0 and at most 1";
        return Err(format!("[default] compact_at is {range}, not {compact_at}"));
    }
    let tenth = limits.context.map(|tokens| tokens / 10 * 4);
    let max_depth = max_depth.unwrap_or(config::max_depth());
    Ok((max_inline.or(tenth), max_depth, compact_at))
}

impl Config {
    /// Where the path `nodes` is compacted before the model is asked again,
    /// if it is: at its tip once its last answer's `tokens` are more than
    /// `compact_at` of the model's context and, if its first answer's are
    /// known and were too, at least a quarter of the context more than
    /// those; and after an `overflow`, at the last answer's parent, whose
    /// request fit, if another answer comes before it.
    pub fn compacts(&self, nodes: &[Node], overflow: bool) -> Option<NodeId> {
        let mut answers = nodes.iter().filter(|node| node.body["role"] == "assistant");
        let first = answers.next()?;
        let last = answers.next_back();
        if overflow {
            return last?.parent.clone();
        }
        let tokens = |node: &Node| node.body["tokens"].as_u64();
        let last = tokens(last.unwrap_or(first))?;
        let context = self.limits.context?;
        let over = |tokens: u64| tokens as f64 > self.compact_at * context as f64;
        let grown = tokens(first)
            .is_none_or(|first| !over(first) || last >= first.saturating_add(context / 4));
        let compacts = over(last) && grown;
        nodes.last().filter(|_| compacts).map(|tip| tip.id.clone())
    }

    /// The text that names `file`, not shown, and says how to read it if
    /// it is text and `read_attachment` is offered.
    pub fn name(&self, file: &File) -> String {
        let size = file.bytes.len();
        let name = file
            .name
            .map_or("A file".into(), |name| format!("File {name}"));
        let (mime, hash) = (file.mime, file.hash);
        let text = Kind::of(mime) == Some(Kind::Text) && self.tool("read_attachment").is_some();
        match size {
            0 => format!("{name} ({mime}) is empty."),
            _ if text => format!(
                "{name} ({mime}, {size} bytes) is not shown. Read it with read_attachment, blob {hash}."
            ),
            _ => format!("{name} ({mime}, {size} bytes) is not shown."),
        }
    }

    /// None to show `file` whole; otherwise the text that names it.
    pub fn not_shown(&self, file: &File) -> Option<String> {
        let size = file.bytes.len() as u64;
        let fits = |input, max: Option<u64>| {
            self.limits.takes(input)
                && max.is_none_or(|max| size.div_ceil(3) * 4 <= max)
                && file.looks_right()
        };
        let fits = match Kind::of(file.mime) {
            _ if size == 0 => false,
            Some(Kind::Text) => self.max_inline.is_none_or(|max| size <= max),
            Some(Kind::Image) => fits(Input::Image, self.limits.max_image),
            Some(Kind::Pdf) => fits(Input::Pdf, self.limits.max_pdf),
            None => false,
        };
        (!fits).then(|| self.name(file))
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
