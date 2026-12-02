use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::mem;
use std::path::Path;
use std::pin::pin;

use actor_host::{Blob, Update};
use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};
use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, Branch, CallId, Close, Event, Fork, NewCall, Outcome, Position,
};
use substructure_agent::{MODEL, Message, Part, TOOL};
use uuid::Uuid;

const MAIN: &str = "main";
/// A question for a person, with body `{"text", "choices"?}`, answered by
/// closing it `ok` with `{"choice"}` or `{"text"}`.
const INTERRUPT: &str = "interrupt";

/// Chats with `main` in `session` on the server at `url`, forking it with
/// `agent`, or `default`, if it is new. Each of `lines` is a turn, or the
/// answer to a question, and what `main` does goes to `out`. `/attach PATH`
/// attaches a file to the next turn. Ctrl-C cancels a turn.
pub async fn chat(
    url: &str,
    session: &str,
    agent: Option<&str>,
    lines: impl Stream<Item = String> + Unpin,
    mut out: impl Write,
) -> Result<()> {
    let mut lines = lines.fuse();
    writeln!(out, "session {session}")?;
    let url = url.trim_end_matches('/');
    let session = Session {
        http: Client::new(),
        url: format!("{url}/sessions/{session}"),
        blobs: format!("{url}/blobs"),
    };
    session.start(agent).await?;
    let mut attached = Vec::new();
    while let Some(line) = lines.next().await {
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if let Some(path) = text.strip_prefix("/attach ") {
            match session.attach(Path::new(path.trim())).await {
                Ok((blob, name)) => {
                    writeln!(out, "[attached {name}, {}, {} bytes]", blob.mime, blob.size)?;
                    let name = Some(name);
                    attached.push(Part::Blob { blob, name });
                }
                Err(error) => writeln!(out, "[error] {error:#}")?,
            }
            continue;
        }
        let request = CallId(Uuid::new_v4().to_string());
        let mut updates = session.subscribe().await?;
        session
            .send(&request, text, mem::take(&mut attached))
            .await?;
        let mut screen = Screen::default();
        let mut interrupt = pin!(tokio::signal::ctrl_c());
        let mut cancelled = false;
        loop {
            tokio::select! {
                update = updates.next() => {
                    let Some(update) = update? else {
                        bail!("the server ended the stream");
                    };
                    if screen.show(update, &request, &mut out)? {
                        break;
                    }
                    if let Some(question) = screen.asked.take() {
                        match lines.next().await {
                            Some(line) => session.answer(question, &line).await?,
                            None => session.cancel(&request).await?,
                        }
                    }
                }
                _ = &mut interrupt, if !cancelled => {
                    session.cancel(&request).await?;
                    cancelled = true;
                }
            }
        }
    }
    Ok(())
}

struct Session {
    http: Client,
    url: String,
    blobs: String,
}

impl Session {
    /// Forks `main` with `agent` if it does not exist. An existing `main`
    /// keeps its agent.
    async fn start(&self, agent: Option<&str>) -> Result<()> {
        let response = self.http.get(self.branch()).send().await?;
        if response.status() == StatusCode::NOT_FOUND {
            let fork = Action::Fork(Fork {
                branch: MAIN.into(),
                tip: None,
                worker: agent.unwrap_or("default").into(),
            });
            return done(self.act(&fork).await?).await;
        }
        let main: Branch = response.error_for_status()?.json().await?;
        if let Some(agent) = agent.filter(|agent| *agent != main.worker) {
            bail!(
                "the session runs agent {}, so it cannot run {agent}",
                main.worker
            );
        }
        Ok(())
    }

    fn branch(&self) -> String {
        format!("{}/branches/{MAIN}", self.url)
    }

    /// Uploads the file at `path`, and names it.
    async fn attach(&self, path: &Path) -> Result<(Blob, String)> {
        let read = std::fs::read(path);
        let bytes = read.with_context(|| format!("could not read {}", path.display()))?;
        let mime = mime(path, &bytes);
        let upload = self.http.post(&self.blobs).header("content-type", mime);
        let uploaded = upload.body(bytes).send().await?.error_for_status()?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        Ok((uploaded.json().await?, name.into_owned()))
    }

    /// Sends `text`, after the `attached` files if any.
    async fn send(&self, id: &CallId, text: &str, attached: Vec<Part>) -> Result<()> {
        let body = if attached.is_empty() {
            json!(text)
        } else {
            let mut message = Message::user(text);
            message.content.splice(0..0, attached);
            json!(message)
        };
        let send = Action::Send(NewCall {
            id: id.clone(),
            kind: BRANCH.into(),
            branch: MAIN.into(),
            body,
            ..Default::default()
        });
        done(self.act(&send).await?).await
    }

    /// Answers with `line`: the choice it names, or else its text.
    async fn answer(&self, question: Question, line: &str) -> Result<()> {
        let line = line.trim();
        let answer = if question.choices.iter().any(|choice| choice == line) {
            json!({ "choice": line })
        } else {
            json!({ "text": line })
        };
        let close = Action::Close(Close {
            body: Some(answer),
            ..Close::new(question.call, Outcome::Ok)
        });
        done(self.act(&close).await?).await
    }

    async fn cancel(&self, id: &CallId) -> Result<()> {
        let close = Action::Close(Close::new(id.clone(), Outcome::Cancelled));
        done(self.act(&close).await?).await
    }

    async fn act(&self, action: &Action) -> Result<Response> {
        Ok(self.http.post(self.branch()).json(action).send().await?)
    }

    /// What happens from the session's head on.
    async fn subscribe(&self) -> Result<Updates> {
        let head = self.http.get(format!("{}/head", self.url)).send().await?;
        let head: Position = head.error_for_status()?.json().await?;
        let url = format!("{}/stream?since={head}", self.url);
        let stream = self.http.get(url).send().await?.error_for_status()?;
        Ok(Updates {
            body: stream.bytes_stream().boxed(),
            buffer: Vec::new(),
        })
    }
}

async fn done(response: Response) -> Result<()> {
    let status = response.status();
    if !status.is_success() {
        bail!("{status}: {}", response.text().await?);
    }
    Ok(())
}

/// Server-sent updates, read one at a time.
struct Updates {
    body: BoxStream<'static, reqwest::Result<Bytes>>,
    buffer: Vec<u8>,
}

#[derive(Deserialize)]
struct Progress {
    call: CallId,
    body: Value,
}

impl Updates {
    async fn next(&mut self) -> Result<Option<Update>> {
        let (mut kind, mut id, mut data) = (String::new(), String::new(), String::new());
        while let Some(line) = self.line().await? {
            if line.is_empty() && !data.is_empty() {
                return Ok(Some(if kind == "progress" {
                    let Progress { call, body } = serde_json::from_str(&data)?;
                    Update::Progress { call, body }
                } else {
                    let position = id.parse()?;
                    let event = serde_json::from_str(&data)?;
                    Update::Event { position, event }
                }));
            }
            let (field, value) = line.split_once(':').unwrap_or((&line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => kind = value.to_owned(),
                "id" => id = value.to_owned(),
                "data" => data.push_str(value),
                _ => {}
            }
        }
        Ok(None)
    }

    async fn line(&mut self) -> Result<Option<String>> {
        loop {
            if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                return Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()));
            }
            match self.body.next().await {
                Some(chunk) => self.buffer.extend_from_slice(&chunk?),
                None => return Ok(None),
            }
        }
    }
}

struct Question {
    call: CallId,
    choices: Vec<String>,
}

/// What a turn on `main` has shown so far.
#[derive(Default)]
struct Screen {
    models: HashSet<CallId>,
    tools: HashMap<CallId, String>,
    /// A question that waits for a line.
    asked: Option<Question>,
    mid_line: bool,
}

impl Screen {
    /// Shows `update`, and says whether it closed `request`.
    fn show(&mut self, update: Update, request: &CallId, out: &mut impl Write) -> Result<bool> {
        match update {
            Update::Progress { call, body } if self.models.contains(&call) => {
                if let Some(text) = body["text"].as_str() {
                    write!(out, "{text}")?;
                    out.flush()?;
                    self.mid_line = !text.ends_with('\n');
                }
            }
            Update::Event { event, .. } => match *event {
                Event::CallClosed {
                    call,
                    outcome,
                    body,
                    ..
                } if &call.id == request => {
                    match outcome {
                        Outcome::Ok => self.end_line(out)?,
                        Outcome::Cancelled => self.line(out, "[cancelled]")?,
                        _ => self.line(out, &format!("[error] {}", said(body)))?,
                    }
                    return Ok(true);
                }
                Event::CallOpened { call, body, .. } if call.branch.0 == MAIN => {
                    if call.kind == MODEL {
                        self.models.insert(call.id);
                    } else if call.kind == TOOL {
                        let name = body["name"].as_str().unwrap_or_default().to_owned();
                        self.line(out, &format!("[{name}]"))?;
                        self.tools.insert(call.id, name);
                    } else if call.kind == INTERRUPT {
                        let choices: Vec<String> =
                            serde_json::from_value(body["choices"].clone()).unwrap_or_default();
                        let text = body["text"].as_str().unwrap_or_default();
                        let mut question = format!("[?] {text}");
                        if !choices.is_empty() {
                            question += &format!(" ({})", choices.join(", "));
                        }
                        self.line(out, &question)?;
                        self.asked = Some(Question {
                            call: call.id,
                            choices,
                        });
                    }
                }
                Event::CallClosed { call, outcome, .. } => {
                    if let Some(name) = self.tools.remove(&call.id) {
                        let outcome = if outcome == Outcome::Ok {
                            "ok"
                        } else {
                            "error"
                        };
                        self.line(out, &format!("[{name} {outcome}]"))?;
                    }
                }
                _ => {}
            },
            Update::Progress { .. } => {}
        }
        Ok(false)
    }

    fn line(&mut self, out: &mut impl Write, text: &str) -> Result<()> {
        self.end_line(out)?;
        writeln!(out, "{text}")?;
        Ok(())
    }

    fn end_line(&mut self, out: &mut impl Write) -> Result<()> {
        if self.mid_line {
            writeln!(out)?;
            self.mid_line = false;
        }
        Ok(())
    }
}

/// The type of the file at `path` by its extension, or else text if it is
/// UTF-8.
fn mime(path: &Path, bytes: &[u8]) -> &'static str {
    let extension = path.extension().and_then(|extension| extension.to_str());
    match extension.unwrap_or_default().to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "csv" => "text/csv",
        "md" => "text/markdown",
        _ if std::str::from_utf8(bytes).is_ok() => "text/plain",
        _ => "application/octet-stream",
    }
}

fn said(body: Option<Value>) -> String {
    match body {
        Some(Value::String(text)) => text,
        Some(body) => body.to_string(),
        None => String::new(),
    }
}
