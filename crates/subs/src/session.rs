use std::time::Duration;

use anyhow::Result;
use reqwest::Response;
use reqwest::header::ACCEPT;
use serde::Deserialize;
use substructure::{Event, Position, Time};
use tokio::time::sleep;

use crate::api::{Api, answered, of_session};

/// How long after a stream ends it is opened again.
const AGAIN: Duration = Duration::from_secs(1);

/// A session, as subs lists it.
#[derive(Debug, Deserialize)]
pub struct Summary {
    pub session: String,
    pub owner: String,
    pub at: Time,
    pub status: Option<String>,
}

/// The `limit` sessions last active, the latest first: of `owner` and with
/// `status`, if given.
pub async fn sessions(
    api: &Api,
    owner: Option<&str>,
    status: Option<&str>,
    limit: usize,
) -> Result<Vec<Summary>> {
    let limit = limit.to_string();
    let mut query = vec![("limit", limit.as_str())];
    query.extend(owner.map(|owner| ("owner", owner)));
    query.extend(status.map(|status| ("status", status)));
    let answer = api.get(&["sessions"], &query).send().await?;
    Ok(answered(answer).await?.json().await?)
}

/// Everything in `session`'s log.
pub async fn events(api: &Api, session: &str) -> Result<Vec<Event>> {
    let answer = api
        .get(&["sessions", session, "events"], &[])
        .send()
        .await?;
    Ok(of_session(session, answer).await?.json().await?)
}

/// Gives `see` each event of `session` from `since` and as they happen,
/// until it answers false. A stream that ends is opened again where it
/// left off, as when subs restarts.
pub async fn watch(
    api: &Api,
    session: &str,
    mut since: Position,
    mut see: impl FnMut(Event) -> Result<bool>,
) -> Result<()> {
    loop {
        let from = since.to_string();
        let asked = api.get(&["sessions", session, "events"], &[("since", &from)]);
        if let Ok(answer) = asked.header(ACCEPT, "text/event-stream").send().await
            && !answer.status().is_server_error()
        {
            let mut stream = Stream::new(of_session(session, answer).await?);
            while let Some(event) = stream.next().await? {
                since += 1;
                if !see(event)? {
                    return Ok(());
                }
            }
        }
        sleep(AGAIN).await;
    }
}

/// The stored events a stream sends.
struct Stream {
    answer: Response,
    read: Vec<u8>,
}

impl Stream {
    fn new(answer: Response) -> Self {
        Self {
            answer,
            read: Vec::new(),
        }
    }

    /// The next stored event, or `None` once the stream ends. Only a stored
    /// event has an id: progress and comments are passed over.
    async fn next(&mut self) -> Result<Option<Event>> {
        loop {
            while let Some(end) = self.read.windows(2).position(|two| two == b"\n\n") {
                let sent: Vec<u8> = self.read.drain(..end + 2).collect();
                let sent = String::from_utf8_lossy(&sent);
                let field = |name| sent.lines().find_map(|line| line.strip_prefix(name));
                if let (Some(_), Some(data)) = (field("id: "), field("data: ")) {
                    return Ok(Some(serde_json::from_str(data)?));
                }
            }
            match self.answer.chunk().await {
                Ok(Some(chunk)) => self.read.extend(chunk),
                Ok(None) | Err(_) => return Ok(None),
            }
        }
    }
}
