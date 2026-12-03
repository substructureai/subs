use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use substructure::{Action, Close, Command, Outcome};

use crate::{Executor, Run};

/// Closes a call `ok` at its body's `at`, in milliseconds since the epoch.
pub struct Timer;

#[async_trait]
impl Executor for Timer {
    async fn run(&self, run: Run) -> Command {
        let close = match run.body["at"].as_u64() {
            Some(at) => {
                let at = SystemTime::UNIX_EPOCH + Duration::from_millis(at);
                if let Ok(wait) = at.duration_since(SystemTime::now()) {
                    tokio::time::sleep(wait).await;
                }
                Close::new(run.call.id, Outcome::Ok)
            }
            None => Close {
                body: Some("a timer's body is {\"at\": ms since the epoch}".into()),
                ..Close::new(run.call.id, Outcome::Error)
            },
        };
        Command::Act(Action::Close(close))
    }
}
