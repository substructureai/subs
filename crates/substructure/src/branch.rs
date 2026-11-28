use crate::{CallId, NodeId, Position};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Branch {
    pub tip: Option<NodeId>,
    pub worker: String,
    pub serving: Option<CallId>,
    /// Branch calls waiting to be served, oldest first.
    pub mailbox: Vec<CallId>,
    pub deciding: Option<CallId>,
    due: bool,
    seen: Position,
}

pub(crate) enum Next {
    Decide(CallId),
    Close(CallId),
}

impl Branch {
    pub(crate) fn receive(&mut self, call: &CallId) {
        self.due |= self.serving.is_some();
        self.mailbox.push(call.clone());
    }

    pub(crate) fn decide(&mut self, serving: &CallId, decision: &CallId, at: Position) {
        self.mailbox.retain(|call| call != serving);
        self.serving = Some(serving.clone());
        self.deciding = Some(decision.clone());
        self.due = false;
        self.seen = at;
    }

    /// A call this branch made while serving `served` has closed.
    pub(crate) fn hear(&mut self, served: &CallId) {
        self.due |= self.serving.as_ref() == Some(served);
    }

    pub(crate) fn end(&mut self, call: &CallId) {
        self.mailbox.retain(|waiting| waiting != call);
        if self.serving.as_ref() == Some(call) {
            self.serving = None;
            self.due = false;
        }
        if self.deciding.as_ref() == Some(call) {
            self.deciding = None;
        }
    }

    pub(crate) fn next(&self, quiet: impl Fn(&CallId) -> bool) -> Option<Next> {
        if self.deciding.is_some() {
            return None;
        }
        match &self.serving {
            Some(served) if self.due => Some(Next::Decide(served.clone())),
            Some(served) if quiet(served) => Some(Next::Close(served.clone())),
            Some(_) => None,
            None => self.mailbox.first().cloned().map(Next::Decide),
        }
    }

    pub(crate) fn seen(&self) -> Position {
        self.seen
    }
}
