use chrono::{DateTime, FixedOffset};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, ToolAnnotations};
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{BRANCH, Event, Position, Time};
use substructure_host::{Blobs, Owner, Run};

use crate::blob::stored;
use crate::error::say;
use crate::{Catalog, Log, MODEL, Reach, Tool, fold, mcp_tools, nodes, prompts};

/// The MCP server of sessions, which runs in this process.
pub const SESSIONS: &str = "sessions";

/// Its tool that reads one.
pub const SESSION_READ: &str = "session_read";

/// The most text it answers with, in characters.
const SHOWN: usize = 50_000;

/// What `session_read` is asked with.
#[derive(Deserialize)]
struct Read {
    session: String,
    #[serde(default)]
    calls: Vec<Position>,
    before: Option<Position>,
}

/// That tool, as MCP has it.
pub fn listed() -> rmcp::model::Tool {
    let number = json!({"type": "integer", "minimum": 0});
    let schema = json!({
        "type": "object",
        "properties": {
            "session": {"type": "string", "description": prompts::SESSION},
            "calls": {"type": "array", "items": number, "description": prompts::SESSION_CALLS},
            "before": {"type": "integer", "minimum": 0, "description": prompts::SESSION_BEFORE},
        },
        "required": ["session"],
    });
    let schema = schema.as_object().cloned().unwrap_or_default();
    let hints = ToolAnnotations::new().read_only(true).open_world(false);
    rmcp::model::Tool::new(SESSION_READ, prompts::SESSION_READ, schema).with_annotations(hints)
}

/// The tools a model is offered.
pub fn tools() -> Result<Vec<Tool>, String> {
    mcp_tools(SESSIONS, &json!({ "tools": [listed()] }))
}

/// What tool `name` answers `arguments` with, for the call of `run`, which
/// reaches the sessions of its toolsets' owners. Any other session is as one
/// that does not exist.
pub async fn call(
    run: &Run,
    catalog: &dyn Catalog,
    blobs: &dyn Blobs,
    name: &str,
    arguments: JsonObject,
) -> Result<CallToolResult, String> {
    if name != SESSION_READ {
        return Err(prompts::no_tool(name));
    }
    let asked = Read::deserialize(Value::Object(arguments)).map_err(say)?;
    let config = fold(&nodes(run, run.call.from.as_ref()).await?)?;
    let reach = Reach::of_call(catalog, run, config.as_ref()).await?;
    if owner(run, &reach, &asked.session).await?.is_none() {
        return Err(prompts::no_session(&asked.session));
    }
    let shown = read(run, blobs, &asked).await?;
    Ok(CallToolResult::success(vec![ContentBlock::text(shown)]))
}

/// The owner of `session`, if the call of `run`, which has `reach`, can read
/// it.
pub async fn owner(run: &Run, reach: &Reach, session: &str) -> Result<Option<Owner>, String> {
    let owner = run.host.owner(session).await.map_err(say)?;
    Ok(
        owner
            .filter(|owner| owner.tenant == run.owner.tenant && reach.sessions.contains(&owner.id)),
    )
}

/// The session as a person reads it: its last requests, with what was said
/// and the calls made, or all of the calls asked for.
async fn read(run: &Run, blobs: &dyn Blobs, asked: &Read) -> Result<String, String> {
    let (host, tenant) = (&run.host, &run.owner.tenant);
    let now = Time::now();
    let head = host.head(&asked.session).await.map_err(say)?;
    let events = host.events(&asked.session, 0, head, None).await;
    let events = events.map_err(say)?;
    let mut log = Log::new(utc, true);
    let wanted: Vec<_> = asked
        .calls
        .iter()
        .filter_map(|at| opens(&events, *at))
        .collect();
    for mut event in events {
        let whole = match &event {
            Event::CallOpened { call, .. } | Event::CallClosed { call, .. } => match wanted.len() {
                0 => [BRANCH, MODEL].contains(&&*call.kind),
                _ => wanted.contains(&call.id),
            },
            _ => false,
        };
        if whole {
            let body = match &mut event {
                Event::CallOpened { body, .. } => Some(body),
                Event::CallClosed { body, .. } => body.as_mut(),
                _ => None,
            };
            if let Some(body) = body {
                filled(blobs, tenant, body).await?;
            }
        }
        log.add(event, now);
    }
    if !asked.calls.is_empty() {
        let mut shown = Vec::new();
        for at in &asked.calls {
            let call = log.call(*at, now);
            shown.push(call.ok_or_else(|| prompts::no_call(*at))?);
        }
        return Ok(start(&shown.join("\n")));
    }
    let requests = log.requests(now).into_iter();
    let before = asked.before.unwrap_or(Position::MAX);
    let requests: Vec<_> = requests.filter(|(at, _)| *at < before).collect();
    Ok(last(&requests))
}

fn opens(events: &[Event], at: Position) -> Option<substructure::CallId> {
    match events.get(at)? {
        Event::CallOpened { call, .. } => Some(call.id.clone()),
        _ => None,
    }
}

/// Puts in `value` the text of each part that is kept in a blob.
async fn filled(blobs: &dyn Blobs, tenant: &str, value: &mut Value) -> Result<(), String> {
    let mut left = vec![value];
    while let Some(value) = left.pop() {
        match value {
            Value::Array(items) => left.extend(items),
            Value::Object(fields) => {
                let hash = fields
                    .get("blob")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                match hash.filter(|_| fields.get("type") == Some(&json!("text"))) {
                    Some(hash) => {
                        let bytes = stored(blobs, tenant, &hash).await?;
                        let text = String::from_utf8_lossy(&bytes);
                        fields.insert("text".into(), json!(text));
                        fields.remove("blob");
                    }
                    None => left.extend(fields.values_mut()),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The last of `requests` that fit, and where to read those before them.
fn last(requests: &[(Position, String)]) -> String {
    let mut from = requests.len();
    let mut length = 0;
    for (at, (_, shown)) in requests.iter().enumerate().rev() {
        length += shown.chars().count();
        if length > SHOWN && from < requests.len() {
            break;
        }
        from = at;
    }
    let shown: Vec<_> = requests
        .iter()
        .skip(from)
        .map(|(_, shown)| &**shown)
        .collect();
    let shown = start(&shown.join("\n"));
    match requests.get(from).filter(|_| from > 0) {
        Some((before, _)) => format!("{}\n\n{shown}", prompts::earlier(from, *before)),
        None => shown,
    }
}

/// `text`, or as much of its start as fits.
fn start(text: &str) -> String {
    match text.char_indices().nth(SHOWN) {
        Some((end, _)) => {
            let left = text[end..].chars().count();
            format!("{}\n\n{}", &text[..end], prompts::cut(left))
        }
        None => text.to_owned(),
    }
}

fn utc(time: Time) -> DateTime<FixedOffset> {
    let time = i64::try_from(time.0).ok();
    let time = time.and_then(DateTime::from_timestamp_millis);
    time.unwrap_or_default().fixed_offset()
}
