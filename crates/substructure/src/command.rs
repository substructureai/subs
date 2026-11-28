use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::{Actor, BranchName, CallId, Event, NodeId, Outcome, Time};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    Send(NewCall),
    Move(Move),
    Reply(Reply),
    Cancel {
        call: CallId,
    },
    Dispatched {
        call: CallId,
        attempt: u32,
        executor: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewCall {
    pub id: CallId,
    pub kind: String,
    pub branch: BranchName,
    pub from: Option<NodeId>,
    pub trace: Option<String>,
    pub body: Value,
    pub deadline: Option<Time>,
}

/// Points a branch at `tip`, creating it when it does not exist yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Move {
    pub branch: BranchName,
    pub tip: Option<NodeId>,
    pub worker: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub call: CallId,
    pub outcome: Outcome,
    pub body: Option<Value>,
    pub usage: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Error)]
pub enum Refused {
    #[error("no call {0}")]
    UnknownCall(CallId),
    #[error("no branch {0}")]
    UnknownBranch(BranchName),
    #[error("no node {0}")]
    UnknownNode(NodeId),
    #[error("the new branch {0} needs a worker")]
    NoWorker(BranchName),
}

impl Actor {
    pub(crate) fn run(&mut self, command: Command) -> Result<(), Refused> {
        match command {
            Command::Send(call) => self.open(call),
            Command::Move(to) => self.move_branch(to, None),
            Command::Reply(reply) => self.reply(reply),
            Command::Cancel { call } => self.reply(Reply {
                call,
                outcome: Outcome::Cancelled,
                body: None,
                usage: None,
            }),
            Command::Dispatched {
                call,
                attempt,
                executor,
            } => {
                self.calls
                    .get(&call)
                    .ok_or(Refused::UnknownCall(call.clone()))?;
                if self.calls.is_open(&call) {
                    self.emit(Event::CallDispatched {
                        call,
                        attempt,
                        executor,
                    });
                }
                Ok(())
            }
        }
    }

    fn reply(&mut self, reply: Reply) -> Result<(), Refused> {
        self.calls
            .get(&reply.call)
            .ok_or(Refused::UnknownCall(reply.call.clone()))?;
        self.close(&reply.call, reply.outcome, reply.body, reply.usage);
        Ok(())
    }
}
