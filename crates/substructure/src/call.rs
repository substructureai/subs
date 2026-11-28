use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BranchName, CallId, NodeId, Time};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: CallId,
    pub kind: String,
    pub branch: BranchName,
    pub parent: Option<CallId>,
    pub root: CallId,
    pub cause: Option<CallId>,
    pub from: Option<NodeId>,
    pub trace: Option<String>,
    pub body: Value,
    pub deadline: Option<Time>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
    Cancelled,
    TimedOut,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Calls(HashMap<CallId, Entry>);

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    call: Call,
    outcome: Option<Outcome>,
}

impl Calls {
    pub fn get(&self, id: &CallId) -> Option<&Call> {
        self.0.get(id).map(|entry| &entry.call)
    }

    pub fn outcome(&self, id: &CallId) -> Option<Outcome> {
        self.0.get(id).and_then(|entry| entry.outcome)
    }

    pub fn is_open(&self, id: &CallId) -> bool {
        self.0.get(id).is_some_and(|entry| entry.outcome.is_none())
    }

    pub fn open(&mut self, call: Call) {
        let entry = Entry {
            call,
            outcome: None,
        };
        self.0.insert(entry.call.id.clone(), entry);
    }

    pub fn close(&mut self, id: &CallId, outcome: Outcome) {
        if let Some(entry) = self.0.get_mut(id) {
            entry.outcome = Some(outcome);
        }
    }
}
