use crate::{CallId, NodeId, Position};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Branch {
    pub tip: Option<NodeId>,
    pub worker: String,
    pub serving: Option<CallId>,
    /// Branch calls waiting to be served, oldest first.
    pub mailbox: Vec<CallId>,
    pub deciding: Option<CallId>,
    pub(crate) decision_due: bool,
    pub(crate) decided_at: Position,
}

impl Branch {
    pub(crate) fn receive(&mut self, call: &CallId) {
        self.decision_due |= self.serving.is_some();
        self.mailbox.push(call.clone());
    }

    pub(crate) fn serve(&mut self, served: &CallId, decision: &CallId, at: Position) {
        self.mailbox.retain(|call| call != served);
        self.serving = Some(served.clone());
        self.deciding = Some(decision.clone());
        self.decision_due = false;
        self.decided_at = at;
    }

    /// A call this branch made while serving `served` has closed.
    pub(crate) fn child_closed(&mut self, served: &CallId) {
        self.decision_due |= self.serving.as_ref() == Some(served);
    }

    pub(crate) fn end(&mut self, call: &CallId) {
        self.mailbox.retain(|waiting| waiting != call);
        if self.serving.as_ref() == Some(call) {
            self.serving = None;
            self.decision_due = false;
        }
        if self.deciding.as_ref() == Some(call) {
            self.deciding = None;
        }
    }
}
