use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use serde_json::Value;
use substructure::{CallId, Event, Position};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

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
