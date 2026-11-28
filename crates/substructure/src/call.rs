use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BranchName, CallId, NodeId, Time};

pub const BRANCH: &str = "branch";
pub const DECIDE: &str = "decide";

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
    children: Vec<CallId>,
}

impl Calls {
    pub fn get(&self, id: &CallId) -> Option<&Call> {
        self.0.get(id).map(|entry| &entry.call)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Call> {
        self.0.values().map(|entry| &entry.call)
    }

    pub fn outcome(&self, id: &CallId) -> Option<Outcome> {
        self.0.get(id).and_then(|entry| entry.outcome)
    }

    pub fn is_open(&self, id: &CallId) -> bool {
        self.0.get(id).is_some_and(|entry| entry.outcome.is_none())
    }

    pub fn open(&mut self, call: Call) {
        if let Some(parent) = call.parent.as_ref().and_then(|id| self.0.get_mut(id)) {
            parent.children.push(call.id.clone());
        }
        let entry = Entry {
            call,
            outcome: None,
            children: Vec::new(),
        };
        self.0.insert(entry.call.id.clone(), entry);
    }

    pub fn close(&mut self, id: &CallId, outcome: Outcome) {
        if let Some(entry) = self.0.get_mut(id) {
            entry.outcome = Some(outcome);
        }
    }

    pub fn open_children(&self, id: &CallId) -> impl Iterator<Item = &Call> {
        let children = self.0.get(id).map_or(&[][..], |entry| &entry.children);
        children
            .iter()
            .filter(|child| self.is_open(child))
            .filter_map(|child| self.get(child))
    }

    /// The open calls under `id`, innermost first.
    pub fn open_under(&self, id: &CallId) -> Vec<CallId> {
        let mut under = Vec::new();
        for child in self.open_children(id) {
            under.extend(self.open_under(&child.id));
            under.push(child.id.clone());
        }
        under
    }

    pub fn is_quiet(&self, id: &CallId) -> bool {
        self.open_children(id).next().is_none()
    }

    /// The branch of the call that `id` was made under.
    pub fn maker(&self, id: &CallId) -> Option<&BranchName> {
        let parent = self.get(id)?.parent.as_ref()?;
        self.get(parent).map(|parent| &parent.branch)
    }

    /// The branch where a reply to `id` becomes a node: the maker's, when
    /// the call was made from a node.
    pub fn answered_on(&self, id: &CallId) -> Option<&BranchName> {
        self.get(id)?.from.as_ref()?;
        self.maker(id)
    }
}
