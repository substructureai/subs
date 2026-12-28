use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use substructure::Time;
use tokio::runtime::Handle;

use crate::store::{blocking, lock};
use crate::{Database, StoreError};

/// How long a login lasts unused.
const UNUSED: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// How long the turn before still counts, for a client that lost the reply.
const LOST: Duration = Duration::from_secs(60);

/// Logins to subs, in the sessions' database, on a connection of their own.
/// Each refresh of one takes the turn the last gave, and gives the next.
pub struct Logins {
    db: Arc<Mutex<Database>>,
}

impl Logins {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Ok(Self {
            db: Arc::new(Mutex::new(Database::open(path)?)),
        })
    }

    /// Starts login `id` at turn 0, and forgets those unused for 30 days.
    pub async fn start(&self, id: &str, now: Time) -> Result<(), StoreError> {
        let id = id.to_owned();
        let before = ago(now, UNUSED);
        self.with_db(move |db| {
            db.delete_logins(before)?;
            db.put_login(&id, 0, now)
        })
        .await
    }

    /// The turn after `turn` of login `id`; or the same one again, if asked
    /// within a minute. None if the login has ended. An older turn ends it,
    /// as its token was used twice.
    pub async fn refresh(&self, id: &str, turn: u64, now: Time) -> Result<Option<u64>, StoreError> {
        let id = id.to_owned();
        self.with_db(move |db| {
            let Some((at_turn, at)) = db.login(&id)? else {
                return Ok(None);
            };
            if at >= ago(now, UNUSED) {
                if turn == at_turn {
                    db.put_login(&id, turn + 1, now)?;
                    return Ok(Some(turn + 1));
                }
                if turn + 1 == at_turn && at >= ago(now, LOST) {
                    return Ok(Some(at_turn));
                }
            }
            db.delete_login(&id)?;
            Ok(None)
        })
        .await
    }

    async fn with_db<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Database) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let db = self.db.clone();
        let runtime = Handle::try_current()?;
        blocking(&runtime, move || work(&lock(&db))).await?
    }
}

fn ago(now: Time, long: Duration) -> Time {
    Time(now.0.saturating_sub(long.as_millis() as u64))
}
