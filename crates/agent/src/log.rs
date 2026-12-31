use std::collections::HashMap;

use chrono::{DateTime, FixedOffset};
use serde_json::Value;
use substructure::{BRANCH, Call, CallId, DECIDE, Event, Outcome, Position, Time};

use crate::{FILES, prompts};

/// The most characters of an error on a call's line.
const ERROR: usize = 160;

/// A session's log, as a person reads it: its requests, and the calls each
/// made, by the position each opened at.
pub struct Log {
    /// A time, where the reader is.
    local: fn(Time) -> DateTime<FixedOffset>,
    /// Whether to show what was said, and not only what was done.
    text: bool,
    steps: Vec<Step>,
    at: HashMap<CallId, usize>,
    next: Position,
}

/// A call, and how it closed.
struct Step {
    position: Position,
    opened: Time,
    call: Call,
    body: Value,
    closed: Option<Closed>,
}

struct Closed {
    at: Time,
    outcome: Outcome,
    body: Value,
    attributes: Value,
}

impl Log {
    pub fn new(local: fn(Time) -> DateTime<FixedOffset>, text: bool) -> Self {
        Self {
            local,
            text,
            steps: Vec::new(),
            at: HashMap::new(),
            next: 0,
        }
    }

    /// Adds the log's next event. What to show of it as it happens, if
    /// anything: a request as it opens and as it closes, a person asked,
    /// and any other call as it closes.
    pub fn add(&mut self, event: Event, now: Time) -> Option<String> {
        let position = self.next;
        self.next += 1;
        match event {
            Event::CallOpened { at, call, body } => {
                let step = self.steps.len();
                self.at.insert(call.id.clone(), step);
                self.steps.push(Step {
                    position,
                    opened: at,
                    call,
                    body,
                    closed: None,
                });
                let step = &self.steps[step];
                let shown = step.is_request() || step.waits();
                shown.then(|| self.step(step, now))
            }
            Event::CallClosed {
                at,
                call,
                outcome,
                body,
                attributes,
                ..
            } => {
                let step = *self.at.get(&call.id)?;
                self.steps[step].closed = Some(Closed {
                    at,
                    outcome,
                    body: body.unwrap_or_default(),
                    attributes: attributes.unwrap_or_default(),
                });
                let step = &self.steps[step];
                // What a person said is shown as the request opens.
                let shown = match step.is_request() {
                    true => self.line(step, now),
                    false => self.step(step, now),
                };
                step.shows().then_some(shown)
            }
            _ => None,
        }
    }

    /// Every request, each followed by its calls.
    pub fn show(&self, now: Time) -> String {
        let mut all = String::new();
        for (request, shown) in self.shown(now) {
            if !all.is_empty() && request.call.kind == BRANCH {
                all.push('\n');
            }
            all += &shown;
        }
        all
    }

    /// Each request, followed by its calls, and where it opened.
    pub fn requests(&self, now: Time) -> Vec<(Position, String)> {
        let shown = self.shown(now);
        shown.map(|(step, shown)| (step.position, shown)).collect()
    }

    fn shown(&self, now: Time) -> impl Iterator<Item = (&Step, String)> {
        let requests = self.steps.iter().filter(|step| step.is_request());
        requests.map(move |request| {
            let mut shown = self.step(request, now);
            let calls = self.steps.iter().filter(|step| {
                step.call.root == request.call.id && !step.is_request() && step.shows()
            });
            for call in calls {
                shown += &self.step(call, now);
            }
            (request, shown)
        })
    }

    /// Where the last request opened.
    pub fn last(&self) -> Position {
        let last = self.steps.iter().rev().find(|step| step.is_request());
        last.map_or(0, |step| step.position)
    }

    /// All of the call that opened at `position`: what it was given, and
    /// what it closed with.
    pub fn call(&self, position: Position, now: Time) -> Option<String> {
        let step = self.steps.iter().find(|step| step.position == position)?;
        let mut shown = self.line(step, now);
        shown += "\ngiven:\n";
        plain(&step.body, 2, &mut shown);
        if let Some(closed) = &step.closed {
            shown += "\nclosed with:\n";
            plain(&closed.body, 2, &mut shown);
            if !closed.attributes.is_null() {
                shown += "\nattributes:\n";
                plain(&closed.attributes, 2, &mut shown);
            }
        }
        Some(shown)
    }

    /// `step`'s line, and with `text`, what was said, by the person in a
    /// request and by the model as it answered, and the files a call saved.
    fn step(&self, step: &Step, now: Time) -> String {
        let mut shown = self.line(step, now);
        let text = match &step.closed {
            _ if !self.text => return shown,
            _ if step.is_request() => said(&step.body["content"]),
            Some(closed) if step.call.kind == "model" => said(&closed.body["content"]),
            Some(closed) if step.body["server"] == FILES => saved(&closed.body),
            _ => return shown,
        };
        for line in text.lines() {
            shown += format!("{:18}{line}", "").trim_end();
            shown.push('\n');
        }
        shown
    }

    fn line(&self, step: &Step, now: Time) -> String {
        let took = took(
            step.closed.as_ref().map_or(now, |closed| closed.at),
            step.opened,
        );
        let ended = match &step.closed {
            Some(closed) => closed.outcome.as_str(),
            None if step.waits() => "waiting",
            None => "running",
        };
        let opened = (self.local)(step.opened);
        let position = step.position;
        if step.is_request() {
            let mut line = format!(
                "{position:>6}  {}  {}  {took}  {ended}",
                opened.format("%Y-%m-%d %H:%M:%S"),
                step.name(),
            );
            let models = self.steps.iter().filter(|call| {
                call.call.root == step.call.id && call.call.kind == "model" && call.closed.is_some()
            });
            let (mut asked, mut cost) = (0, 0.0);
            for model in models {
                asked += 1;
                cost += model.attribute("cost").unwrap_or_default();
            }
            if asked > 0 {
                let calls = if asked == 1 { "call" } else { "calls" };
                line += &format!("  {asked} model {calls}  ${cost:.4}");
            }
            return line + &step.error() + "\n";
        }
        let name = format!("{}{}", "  ".repeat(self.depth(step)), step.name());
        let mut line = format!(
            "{position:>6}  {}  {name:<32}  {took:>7}  {ended}",
            opened.format("%H:%M:%S")
        );
        if let Some(output) = step.attribute("output") {
            let read = ["input", "cache_read", "cache_write"];
            let read: f64 = read.iter().filter_map(|part| step.attribute(part)).sum();
            line += &format!("  {read} in, {output} out");
            if let Some(cost) = step.attribute("cost") {
                line += &format!("  ${cost:.4}");
            }
        }
        line + &step.error() + "\n"
    }

    /// How many requests it runs under, past the first.
    fn depth(&self, step: &Step) -> usize {
        let parent = |step: &Step| step.call.parent.as_ref().and_then(|id| self.at.get(id));
        let mut depth = 0;
        let mut above = parent(step);
        while let Some(step) = above.and_then(|at| self.steps.get(*at)) {
            above = parent(step);
            depth += usize::from(step.call.kind == BRANCH && above.is_some());
        }
        depth
    }
}

impl Step {
    /// Whether it was sent on its own, under no other call: a request, or a
    /// toolset's call.
    fn is_request(&self) -> bool {
        self.call.parent.is_none()
    }

    /// Whether it waits for a person.
    fn waits(&self) -> bool {
        self.call.kind == "interrupt" && self.closed.is_none()
    }

    /// A decision is shown only if it failed.
    fn shows(&self) -> bool {
        let failed = |closed: &Closed| closed.outcome != Outcome::Ok;
        self.call.kind != DECIDE || self.closed.as_ref().is_some_and(failed)
    }

    fn name(&self) -> String {
        let part = |name: &str| self.body[name].as_str();
        match self.call.kind.as_str() {
            BRANCH if self.call.maker.is_none() => "request".into(),
            BRANCH => format!("branch {}", self.call.branch.0),
            kind => match (part("server"), part("name").or(part("method"))) {
                (Some(server), Some(name)) if kind == "mcp" => format!("{server}.{name}"),
                (Some(server), Some(name)) => format!("{kind} {server}.{name}"),
                (None, Some(name)) if name != kind => format!("{kind} {name}"),
                _ => kind.into(),
            },
        }
    }

    fn attribute(&self, name: &str) -> Option<f64> {
        self.closed.as_ref()?.attributes[name].as_f64()
    }

    /// Why it failed, if it did.
    fn error(&self) -> String {
        let closed = self.closed.as_ref();
        let failed = closed.filter(|closed| closed.outcome != Outcome::Ok);
        let why = failed.and_then(|closed| closed.body["message"].as_str());
        let why = why.and_then(|why| why.lines().next()).unwrap_or_default();
        let short: String = why.chars().take(ERROR).collect();
        match (why.is_empty(), short.len() < why.len()) {
            (true, _) => String::new(),
            (_, true) => format!("  {short}…"),
            _ => format!("  {short}"),
        }
    }
}

fn took(until: Time, since: Time) -> String {
    let ms = until.0.saturating_sub(since.0);
    let seconds = ms / 1000;
    match seconds {
        0..60 => format!("{:.1}s", ms as f64 / 1000.0),
        60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds / 60 % 60),
    }
}

/// The text of a message's `content`, and the name of each file in it.
fn said(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.into();
    }
    let part = |part: &Value| match part["type"].as_str()? {
        "text" => part["text"].as_str().map(str::to_owned),
        "blob" => Some(format!("[{}]", part["name"].as_str().unwrap_or("a file"))),
        _ => None,
    };
    let parts = content.as_array().into_iter().flatten().filter_map(part);
    parts.collect::<Vec<_>>().join("\n")
}

/// The files a call that closed with `body` saved, and their ref, if it is
/// one of the file tools that change files.
fn saved(body: &Value) -> String {
    let saved = serde_json::from_str::<Value>(&said(body)).unwrap_or_default();
    match (saved["changed"].as_array(), saved["ref"].as_str()) {
        (Some(changed), Some(at)) => {
            let changed: Vec<_> = changed.iter().filter_map(Value::as_str).collect();
            prompts::files_at(&changed, at)
        }
        _ => String::new(),
    }
}

/// Writes `value` by the line, with its text as it is, `indent` in. A tool
/// call's `arguments` are JSON in text, and are written as what they say.
fn plain(value: &Value, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match value {
        Value::Object(fields) => {
            for (name, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
                let parsed = value.as_str().filter(|_| name == "arguments");
                let parsed = parsed.and_then(|text| serde_json::from_str(text).ok());
                let value = parsed.as_ref().unwrap_or(value);
                match short(value) {
                    Some(value) => *out += &format!("{pad}{name}: {value}\n"),
                    None => {
                        *out += &format!("{pad}{name}:\n");
                        plain(value, indent + 2, out);
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                let mut written = String::new();
                plain(item, indent + 2, &mut written);
                *out += &format!("{pad}- {}", written.get(indent + 2..).unwrap_or("\n"));
            }
        }
        Value::String(text) => {
            for line in text.lines() {
                *out += &format!("{pad}{line}\n");
            }
        }
        value => *out += &format!("{pad}{value}\n"),
    }
}

/// `value`, if it fits on its name's line.
fn short(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if text.contains('\n') => None,
        Value::String(text) => Some(text.clone()),
        Value::Object(fields) if !fields.is_empty() => None,
        Value::Array(items) if !items.is_empty() => None,
        value => Some(value.to_string()),
    }
}
