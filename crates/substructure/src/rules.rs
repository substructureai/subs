use serde_json::Value;

use crate::{Actor, Call, CallId, Event, Move, NewCall, Outcome, Refused};

impl Actor {
    pub(crate) fn open(&mut self, new: NewCall) -> Result<(), Refused> {
        if self.calls.get(&new.id).is_some() {
            return Ok(());
        }
        if !self.branches.contains_key(&new.branch) {
            return Err(Refused::UnknownBranch(new.branch));
        }
        if let Some(from) = &new.from
            && self.history.get(from).is_none()
        {
            return Err(Refused::UnknownNode(from.clone()));
        }
        let call = Call {
            root: new.id.clone(),
            id: new.id,
            kind: new.kind,
            branch: new.branch,
            parent: None,
            cause: None,
            from: new.from,
            trace: new.trace,
            body: new.body,
            deadline: new.deadline,
        };
        self.emit(Event::CallOpened { call });
        Ok(())
    }

    pub(crate) fn close(
        &mut self,
        id: &CallId,
        outcome: Outcome,
        body: Option<Value>,
        usage: Option<Value>,
    ) {
        if self.calls.is_open(id) {
            self.emit(Event::CallClosed {
                call: id.clone(),
                outcome,
                body,
                usage,
            });
        }
    }

    pub(crate) fn move_branch(&mut self, to: Move, by: Option<CallId>) -> Result<(), Refused> {
        if let Some(tip) = &to.tip
            && self.history.get(tip).is_none()
        {
            return Err(Refused::UnknownNode(tip.clone()));
        }
        if to.worker.is_none() && !self.branches.contains_key(&to.branch) {
            return Err(Refused::NoWorker(to.branch));
        }
        self.emit(Event::BranchMoved {
            branch: to.branch,
            tip: to.tip,
            worker: to.worker,
            by,
        });
        Ok(())
    }
}
