use crate::{CallId, NodeId, Position};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Branch {
    pub tip: Option<NodeId>,
    pub worker: String,
    pub serving: Option<CallId>,
    /// Branch calls waiting to be served, oldest first.
    pub mailbox: Vec<CallId>,
    pub deciding: Option<CallId>,
}

/// A branch and what its next decision needs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lane {
    pub branch: Branch,
    pub decision_due: bool,
    pub decided_at: Position,
}

impl Lane {
    pub fn receive(&mut self, call: &CallId) {
        self.decision_due |= self.branch.serving.is_some();
        self.branch.mailbox.push(call.clone());
    }

    pub fn serve(&mut self, served: &CallId, decision: &CallId, at: Position) {
        self.branch.mailbox.retain(|call| call != served);
        self.branch.serving = Some(served.clone());
        self.branch.deciding = Some(decision.clone());
        self.decision_due = false;
        self.decided_at = at;
    }

    /// A call this branch made while serving `served` has closed.
    pub fn child_closed(&mut self, served: &CallId) {
        self.decision_due |= self.branch.serving.as_ref() == Some(served);
    }

    pub fn end(&mut self, call: &CallId) {
        let branch = &mut self.branch;
        branch.mailbox.retain(|waiting| waiting != call);
        if branch.serving.as_ref() == Some(call) {
            branch.serving = None;
            self.decision_due = false;
        }
        if branch.deciding.as_ref() == Some(call) {
            branch.deciding = None;
        }
    }
}
