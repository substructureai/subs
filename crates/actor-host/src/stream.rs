use futures_util::future::{self, BoxFuture};
use futures_util::stream::{self, BoxStream};
use futures_util::{FutureExt, StreamExt};
use serde_json::Value;
use substructure::{CallId, Event, Position};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::StoreError;

#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    Event {
        position: Position,
        event: Box<Event>,
    },
    Progress {
        call: CallId,
        body: Value,
    },
}

pub type Updates = BoxStream<'static, Update>;

/// How many updates a subscriber can fall behind.
const MAX_BEHIND: usize = 1000;

/// How many stored events a stream reads at a time.
pub const PAGE: usize = 500;

/// One step of a stream's catch-up.
pub enum Page {
    /// A full page of stored events, and where the next page starts.
    Stored(Vec<Update>, Position),
    /// The last stored events, then the live feed.
    Live(Updates),
}

/// The updates of `first`, then of each page `read` reads in turn as the
/// reader gets to it, until one joins the live feed. A failed read ends
/// the stream.
pub fn catch_up(
    first: Page,
    read: impl Fn(Position) -> BoxFuture<'static, Result<Page, StoreError>> + Send + 'static,
) -> Updates {
    let first = future::ready(Ok(first)).boxed();
    let pages = stream::unfold((Some(first), read), |(page, read)| async move {
        match page?.await {
            Ok(Page::Stored(updates, next)) => {
                let next = read(next);
                Some((stream::iter(updates).boxed(), (Some(next), read)))
            }
            Ok(Page::Live(updates)) => Some((updates, (None, read))),
            Err(error) => {
                tracing::error!(%error, "a stream could not read the store");
                None
            }
        }
    });
    pages.flatten().boxed()
}

/// Numbers `events` with their positions, from `since`.
pub fn numbered(since: Position, events: impl IntoIterator<Item = Event>) -> Vec<Update> {
    let numbered = (since..).zip(events);
    let numbered = numbered.map(|(position, event)| Update::Event {
        position,
        event: event.into(),
    });
    numbered.collect()
}

#[derive(Default)]
pub struct Subscribers(Vec<Subscriber>);

struct Subscriber {
    session: String,
    since: Position,
    updates: mpsc::Sender<Update>,
}

impl Subscribers {
    /// A stream of `stored`, then of what is published to `session`,
    /// without events before `since`.
    pub fn add(&mut self, session: &str, since: Position, stored: Vec<Update>) -> Updates {
        let (updates, live) = mpsc::channel(MAX_BEHIND);
        self.0.retain(|subscriber| !subscriber.updates.is_closed());
        self.0.push(Subscriber {
            session: session.to_owned(),
            since,
            updates,
        });
        stream::iter(stored)
            .chain(ReceiverStream::new(live))
            .boxed()
    }

    /// Drops a subscriber that is gone or too far behind, which ends its
    /// stream.
    pub fn publish(&mut self, session: &str, update: Update) {
        let before = |since| matches!(update, Update::Event { position, .. } if position < since);
        self.0.retain(|subscriber| {
            subscriber.session != session
                || before(subscriber.since)
                || subscriber.updates.try_send(update.clone()).is_ok()
        });
    }
}
