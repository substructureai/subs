mod actions;

pub use actions::{Actions, command};

use serde::Deserialize;
use serde_json::Value;
use substructure::{
    BRANCH, Branch, Call, CallId, DECIDE, Decision, Event, Node, NodeId, Outcome, Time,
};
use substructure_host::Run;

use crate::error::say;
use crate::{CONTEXT_OVERFLOW, INTERRUPT, MODEL, Message, Part, Role, Stop, Usage, prompts};

/// What a decision is about: its branch, its request, and the calls under
/// the request that closed in the decision's range.
pub struct Turn {
    /// The branch as it is now.
    pub branch: Branch,
    /// The request's body, once it has opened.
    pub request: Option<Value>,
    /// The calls under the request that closed in the decision's range, in
    /// order, but for those the request's own decisions closed, which knew,
    /// and background subagents'. [`Turn::read`] keeps a tool result only
    /// if it answers one of `unanswered`, once; any other call is kept only
    /// if it was made after the branch was last reset.
    /// Each is new to this decision.
    pub closed: Vec<Closed>,
    /// Every call under the request that has closed, in order, but
    /// background subagents'.
    pub finished: Vec<Closed>,
    /// The background subagent calls under the request that closed, whose
    /// answers no node appended under it names: see [`background`].
    pub pending: Vec<Closed>,
    /// The tool calls of the last answer on the branch's path that no
    /// result after it answers, as [`Turn::read`] sets them.
    pub unanswered: Vec<String>,
    /// The nodes on the path to the branch's tip, once the request has
    /// opened: the one read of the path a decision needs.
    pub nodes: Vec<Node>,
    id: CallId,
    made: Vec<(Call, Value)>,
    ended: Vec<CallId>,
    decisions: Vec<CallId>,
}

/// A call under the request that closed.
#[derive(Clone)]
pub struct Closed {
    pub call: Call,
    /// What it was made with.
    pub body: Value,
    pub outcome: Outcome,
    /// Its close body, or its outcome when it has none.
    pub result: Value,
    /// Its close attributes, such as a model's token counts.
    pub attributes: Option<Value>,
    /// When it closed.
    pub at: Time,
}

impl Turn {
    /// The turn of the decision `run` asks for, read from where its request
    /// opened.
    pub async fn read(run: &Run) -> Result<Self, String> {
        let decision: Decision = serde_json::from_value(run.body.clone()).map_err(say)?;
        let (host, session) = (&run.host, &run.session);
        let branch = host.branch(session, &decision.branch).await.map_err(say)?;
        let branch = branch.ok_or("the branch is gone")?;
        let opened = host.opened(session, &decision.current).await.map_err(say)?;
        let Some((start, _)) = opened else {
            return Ok(Self::new(branch, decision.current, &[], &[]));
        };
        let events = async |since, until| {
            let events = host.events(session, since, until, Some(&branch.name));
            events.await.map_err(say)
        };
        let context = events(start, decision.since).await?;
        let new = events(decision.since, decision.until).await?;
        let mut turn = Self::new(branch, decision.current, &context, &new);
        turn.nodes = nodes(run, turn.branch.tip.as_ref()).await?;
        turn.keep_answers(unanswered(&turn.nodes));
        Ok(turn)
    }

    /// Sets `unanswered`, and keeps of the tool results in `closed` only
    /// those that answer one of them, each once.
    fn keep_answers(&mut self, unanswered: Vec<String>) {
        let mut open = unanswered.clone();
        self.closed.retain(|closed| {
            let Some(id) = closed.answers() else {
                return true;
            };
            let at = open.iter().position(|open| open == id);
            at.map(|at| open.remove(at)).is_some()
        });
        self.unanswered = unanswered;
    }

    /// The turn of request `id` on `branch`: `context` is what came before
    /// the decision's range, and `new` is the range.
    fn new(branch: Branch, id: CallId, context: &[Event], new: &[Event]) -> Self {
        let mut turn = Self {
            branch,
            request: None,
            closed: Vec::new(),
            finished: Vec::new(),
            pending: Vec::new(),
            unanswered: Vec::new(),
            nodes: Vec::new(),
            id,
            made: Vec::new(),
            ended: Vec::new(),
            decisions: Vec::new(),
        };
        let mut heard = Vec::new();
        // How many of the calls made came before the last reset.
        let mut stale = 0;
        let events = context.iter().map(|event| (event, false));
        for (event, is_new) in events.chain(new.iter().map(|event| (event, true))) {
            match event {
                Event::CallOpened { call, body, .. } if call.id == turn.id => {
                    turn.request = Some(body.clone())
                }
                Event::CallOpened { call, .. }
                    if call.kind == DECIDE && call.parent.as_ref() == Some(&turn.id) =>
                {
                    turn.decisions.push(call.id.clone())
                }
                Event::CallOpened { call, body, .. } if turn.under(call) => {
                    turn.made.push((call.clone(), body.clone()))
                }
                Event::CallClosed {
                    at,
                    call,
                    outcome,
                    body,
                    attributes,
                    by,
                } if turn.under(call) => {
                    turn.ended.push(call.id.clone());
                    let made = turn.made.iter().find(|(made, _)| made.id == call.id);
                    let made = made.map_or(Value::Null, |(_, body)| body.clone());
                    let own = by.as_ref().is_some_and(|by| turn.decisions.contains(by));
                    let closed = Closed {
                        call: call.clone(),
                        body: made,
                        outcome: *outcome,
                        result: body.clone().unwrap_or_else(|| outcome.as_str().into()),
                        attributes: attributes.clone(),
                        at: *at,
                    };
                    if background(&call.kind, &closed.body) {
                        turn.pending.push(closed);
                        continue;
                    }
                    if is_new && !own {
                        turn.closed.push(closed.clone());
                    }
                    turn.finished.push(closed);
                }
                Event::NodeAppended { node, branch, .. } if branch == &turn.branch.name => {
                    heard.extend(node.body["call_id"].as_str().map(str::to_owned))
                }
                Event::BranchReset { branch, .. } if branch == &turn.branch.name => {
                    stale = turn.made.len()
                }
                _ => {}
            }
        }
        let current = &turn.made[stale..];
        let fits = |closed: &Closed| {
            closed.body.get("tool_call_id").is_some()
                || current.iter().any(|(call, _)| call.id == closed.call.id)
        };
        turn.closed.retain(fits);
        turn.pending
            .retain(|closed| !heard.contains(&closed.call.id.0));
        turn
    }

    /// The request's id.
    pub fn id(&self) -> &CallId {
        &self.id
    }

    /// The first call to close that answers each of `unanswered`. A model
    /// may give one tool call id twice, so only calls that closed after its
    /// last answer do.
    pub fn answers(&self) -> Vec<&Closed> {
        let mut open: Vec<&str> = self.unanswered.iter().map(String::as_str).collect();
        let asked = self.finished.iter();
        let asked = asked.rev().take_while(|closed| closed.call.kind != MODEL);
        let since = self.finished.len() - asked.count();
        let answers = self.finished[since..].iter().filter(|closed| {
            let at = closed
                .answers()
                .and_then(|id| open.iter().position(|open| *open == id));
            at.map(|at| open.remove(at)).is_some()
        });
        answers.collect()
    }

    /// The model's last two answers were each cut off in a tool call.
    pub fn cut_again(&self) -> bool {
        let answers = self.finished.iter().rev().filter_map(Closed::answer);
        let cut = |answer: &Result<Message, _>| matches!(answer, Ok(answer) if answer.cut_call().is_some());
        answers.take(2).filter(cut).count() == 2
    }

    fn under(&self, call: &Call) -> bool {
        call.parent.as_ref() == Some(&self.id) && call.kind != DECIDE
    }

    /// A call of `kind` has been made under the request.
    pub fn made(&self, kind: &str) -> bool {
        self.made.iter().any(|(call, _)| call.kind == kind)
    }

    /// The calls made under the request, with their bodies, in order.
    pub fn calls(&self) -> &[(Call, Value)] {
        &self.made
    }

    /// The model has been asked for this request.
    pub fn model_asked(&self) -> bool {
        self.made(MODEL)
    }

    /// How many times the model has been asked for this request.
    pub fn model_calls(&self) -> u64 {
        let asked = self.made.iter().filter(|(call, _)| call.kind == MODEL);
        asked.count() as u64
    }

    /// A summary has been asked for, to compact the branch.
    pub fn compacted(&self) -> bool {
        self.made.iter().any(|(call, body)| summarises(call, body))
    }

    /// How many calls under the request are open: those it waits for,
    /// and background subagents.
    fn open(&self) -> (usize, usize) {
        let open = self.made.iter();
        let open = open.filter(|(call, _)| !self.ended.contains(&call.id));
        let working = open
            .clone()
            .filter(|(call, body)| background(&call.kind, body));
        let working = working.count();
        (open.count() - working, working)
    }
}

impl Closed {
    /// Why it failed: its close body's `message`, or else its text.
    pub fn reason(&self) -> String {
        reason(&self.result)
    }

    /// A background subagent's answer, as a user message naming its call:
    /// `HANDLE answered: TEXT`, or `HANDLE failed: REASON`, the handle
    /// being its branch.
    pub fn heard(&self) -> Message {
        let handle = &self.call.branch;
        let text = match self.outcome {
            Outcome::Ok if self.truncated() => {
                let said = format!("{}\n{}", said(&self.result), prompts::ANSWER_CUT_OFF);
                prompts::answered(&handle.0, &said)
            }
            Outcome::Ok => prompts::answered(&handle.0, &said(&self.result)),
            _ => prompts::failed(&handle.0, &self.reason()),
        };
        Message {
            call_id: Some(self.call.id.0.clone()),
            ..Message::user(text)
        }
    }

    /// A model call's answer, with the `tokens` it used, or why it has
    /// none. None for any other call.
    pub fn answer(&self) -> Option<Result<Message, String>> {
        if self.call.kind != MODEL {
            return None;
        }
        if self.outcome != Outcome::Ok {
            return Some(Err(self.reason()));
        }
        let answer = Message::deserialize(&self.result).map(|answer| Message {
            tokens: self.usage().map(|usage| usage.total()),
            ..match self.stop() {
                Some(Stop::MaxTokens) => answer.cut_off(),
                _ => answer,
            }
        });
        Some(answer.map_err(|_| "the model's answer is unreadable".into()))
    }

    /// Why a model call's model stopped.
    fn stop(&self) -> Option<Stop> {
        Stop::deserialize(&self.attributes.as_ref()?["stop"]).ok()
    }

    /// A subagent's answer was cut off at the output token limit.
    fn truncated(&self) -> bool {
        self.call.kind == BRANCH && self.result["truncated"] == true
    }

    /// A model call's token counts.
    pub fn usage(&self) -> Option<Usage> {
        let counts = self
            .attributes
            .as_ref()
            .filter(|_| self.call.kind == MODEL)?;
        Usage::deserialize(counts).ok()
    }

    /// A model call failed as too long for the model's context.
    pub fn overflowed(&self) -> bool {
        self.call.kind == MODEL && self.result["code"] == CONTEXT_OVERFLOW
    }

    /// A summary's text, as [`Actions::compact`] asks for one, or why
    /// there is none: the request failed, or its answer has no text or was
    /// cut off. None for any other call.
    pub fn summary(&self) -> Option<Result<String, String>> {
        if !summarises(&self.call, &self.body) {
            return None;
        }
        if self.outcome != Outcome::Ok {
            return Some(Err(self.reason()));
        }
        if self.truncated() {
            return Some(Err(
                "the summary was cut off at the output token limit".into()
            ));
        }
        let summary = said(&self.result);
        if summary.trim().is_empty() {
            return Some(Err("the summary has no text".into()));
        }
        Some(Ok(summary))
    }

    /// The tool call it answers: the `tool_call_id` it was made with. An
    /// interrupt answers it only if it fails, so one that asks before a
    /// tool runs refuses it, but never stands in for its result.
    pub fn answers(&self) -> Option<&str> {
        let asked = self.call.kind == INTERRUPT && self.outcome == Outcome::Ok;
        let id = self.body["tool_call_id"].as_str();
        id.filter(|_| !asked)
    }

    /// A tool call's result, answering the tool call it [`answers`]: a
    /// failure's `message`, or else the close body as [`content`] reads
    /// it, which holds only text and files, or else fails naming the part
    /// that is neither. A subagent's says if it was cut off. None for a
    /// call that answers none.
    ///
    /// [`answers`]: Self::answers
    pub fn tool_result(&self) -> Option<Message> {
        let id = self.answers()?;
        let failed = self.outcome != Outcome::Ok;
        let mut content = match self.result["message"].as_str() {
            Some(message) if failed => vec![Part::text(message)],
            _ => content(&self.result),
        };
        if let Some(part) = content.iter().find(|part| !text_or_file(part)) {
            let kind = serde_json::to_value(part).unwrap_or_default();
            let kind = kind["type"].as_str().unwrap_or_default();
            let refused = format!("a tool result holds only text and files, not {kind}");
            return Some(Message::failed(id, refused));
        }
        if self.truncated() {
            content.push(Part::text(prompts::ANSWER_CUT_OFF));
        }
        Some(Message {
            content,
            error: failed,
            ..Message::tool(id, "")
        })
    }
}

/// A call under a request asks for a summary: a `branch` call that
/// answers no tool call and is not a background subagent's, which only
/// [`Actions::compact`] makes.
fn summarises(call: &Call, body: &Value) -> bool {
    call.kind == BRANCH && body.get("tool_call_id").is_none() && !background(&call.kind, body)
}

/// A call of `kind` with `body` is a background subagent's: a `branch`
/// call with `background: true`. The request waits for its answer, but
/// asks the model meanwhile.
pub fn background(kind: &str, body: &Value) -> bool {
    kind == BRANCH && body["background"] == true
}

/// A failed close body's `message`, or else its text.
fn reason(body: &Value) -> String {
    body["message"]
        .as_str()
        .map_or_else(|| text(body), str::to_owned)
}

/// A close body's text, as [`content`] reads it, a text part a line.
pub fn said(body: &Value) -> String {
    let parts = content(body);
    let text = parts.iter().filter_map(|part| match part {
        Part::Text { text, .. } => Some(text.as_str()),
        _ => None,
    });
    text.collect::<Vec<_>>().join("\n")
}

/// The messages of the path `nodes`, passing over config nodes.
pub fn path(nodes: &[Node]) -> Result<Vec<Message>, String> {
    let nodes = nodes
        .iter()
        .filter(|node| node.body.get("config").is_none());
    let messages = nodes.map(|node| Message::deserialize(&node.body));
    messages.collect::<Result<_, _>>().map_err(say)
}

/// The nodes on the path to node `tip` in `run`'s session; none for no tip.
pub async fn nodes(run: &Run, tip: Option<&NodeId>) -> Result<Vec<Node>, String> {
    match tip {
        Some(tip) => run.host.path(&run.session, tip).await.map_err(say),
        None => Ok(Vec::new()),
    }
}

/// A request's user message, its `content`: text, or a list of text and
/// file parts. None for a request with no `content`, such as one that
/// only changes the config.
pub fn user(request: &Value) -> Result<Option<Message>, String> {
    if !request.is_object() {
        return Err("a request is an object".into());
    }
    let parts = match request.get("content") {
        None => return Ok(None),
        Some(Value::String(text)) => return Ok(Some(Message::user(text))),
        Some(parts) => Vec::<Part>::deserialize(parts),
    };
    match parts {
        Ok(parts) if !parts.is_empty() && parts.iter().all(text_or_file) => Ok(Some(Message {
            content: parts,
            ..Message::user("")
        })),
        _ => Err("a request's content is text, or a list of text and file parts".into()),
    }
}

fn text_or_file(part: &Part) -> bool {
    matches!(part, Part::Text { .. } | Part::Blob { .. })
}

/// The tool calls of the last answer on the path `nodes` that no tool
/// result after it answers. A node that is not a message is passed over.
pub fn unanswered(nodes: &[Node]) -> Vec<String> {
    let mut answered = Vec::new();
    for node in nodes.iter().rev() {
        let Ok(message) = Message::deserialize(&node.body) else {
            continue;
        };
        if message.role != Role::Tool {
            let calls = message.content.into_iter().filter_map(|part| match part {
                Part::ToolCall { id, .. } => Some(id),
                _ => None,
            });
            return calls.filter(|id| !answered.contains(id)).collect();
        }
        answered.extend(message.tool_call_id);
    }
    Vec::new()
}

/// A close body as content: its parts, the text parts of a message such as
/// a subagent's answer, or its text.
fn content(result: &Value) -> Vec<Part> {
    let text_parts = |answer: Message| {
        let parts = answer.content.into_iter();
        let text = parts.filter(|part| matches!(part, Part::Text { .. }));
        text.collect()
    };
    Vec::<Part>::deserialize(result)
        .or_else(|_| Message::deserialize(result).map(text_parts))
        .unwrap_or_else(|_| vec![Part::text(text(result))])
}

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}
