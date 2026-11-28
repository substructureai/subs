use std::collections::HashSet;

use serde_json::Value;

use crate::branch::Next;
use crate::call::DECIDE;
use crate::{
    Actor, BranchName, Call, CallId, Decision, Event, Move, NewCall, Node, NodeId, Outcome,
    Refused, Reply,
};

impl Actor {
    pub(crate) fn open_call(
        &mut self,
        new: NewCall,
        parent: Option<&CallId>,
        cause: Option<&CallId>,
    ) -> Result<(), Refused> {
        if self.calls.get(&new.id).is_some() {
            return Ok(());
        }
        self.claim(&new.id.0)?;
        let parent = match parent {
            Some(id) if self.calls.is_open(id) => self.calls.get(id),
            Some(id) => return Err(Refused::Closed(id.clone())),
            None => None,
        };
        self.check(&new, parent)?;
        let inherited = parent.and_then(|parent| parent.deadline);
        let call = Call {
            deadline: new.deadline.into_iter().chain(inherited).min(),
            root: parent.map_or(&new.id, |parent| &parent.root).clone(),
            parent: parent.map(|parent| parent.id.clone()),
            cause: cause.cloned(),
            id: new.id,
            kind: new.kind,
            branch: new.branch,
            from: new.from,
            trace: new.trace,
            body: new.body,
        };
        self.emit(Event::CallOpened { call });
        Ok(())
    }

    fn check(&self, new: &NewCall, parent: Option<&Call>) -> Result<(), Refused> {
        if new.kind == DECIDE {
            return Err(Refused::OpensDecision);
        }
        let Some(branch) = self.branches.get(&new.branch) else {
            return Err(Refused::UnknownBranch(new.branch.clone()));
        };
        if let Some(from) = &new.from {
            let Some(maker) = parent.map(|parent| &parent.branch) else {
                return Err(Refused::SentFromNode(new.id.clone()));
            };
            if self.history.get(from).is_none() {
                return Err(Refused::UnknownNode(from.clone()));
            }
            if !self
                .history
                .on_path(from, self.branches[maker].tip.as_ref())
            {
                return Err(Refused::OffPath {
                    node: from.clone(),
                    branch: maker.clone(),
                });
            }
        }
        if self.config.guarded.contains(&new.kind)
            && let Some(call) = self.unanswered(new.from.as_ref().or(branch.tip.as_ref()))
        {
            return Err(Refused::Unanswered(call.clone()));
        }
        Ok(())
    }

    /// Calls and nodes share one id space, and `/` is left to derived ids.
    pub(crate) fn claim(&self, id: &str) -> Result<(), Refused> {
        if id.contains('/') {
            return Err(Refused::Reserved(id.into()));
        }
        let taken = self.calls.get(&CallId(id.into())).is_some()
            || self.history.get(&NodeId(id.into())).is_some();
        if taken {
            return Err(Refused::Taken(id.into()));
        }
        Ok(())
    }

    fn unanswered(&self, tip: Option<&NodeId>) -> Option<&CallId> {
        let path = self.history.path(tip);
        let on_path: HashSet<_> = path.iter().map(|node| &node.id).collect();
        let answered: HashSet<_> = path
            .iter()
            .filter_map(|node| node.answers.as_ref())
            .collect();
        self.calls
            .iter()
            .filter(|call| !self.config.guarded.contains(&call.kind))
            .filter(|call| {
                call.from
                    .as_ref()
                    .is_some_and(|from| on_path.contains(from))
            })
            .map(|call| &call.id)
            .filter(|id| !answered.contains(id))
            .min()
    }

    pub(crate) fn close(&mut self, reply: Reply) {
        let Reply {
            call: id,
            outcome,
            body,
            usage,
        } = reply;
        let id = &id;
        if !self.calls.is_open(id) {
            return;
        }
        for under in self.calls.open_under(id) {
            self.emit(Event::CallClosed {
                call: under,
                outcome: Outcome::Cancelled,
                body: None,
                usage: None,
            });
        }
        let answer = match (self.calls.answered_on(id), &body) {
            (Some(branch), Some(body)) => Some((branch.clone(), body.clone())),
            _ => None,
        };
        self.emit(Event::CallClosed {
            call: id.clone(),
            outcome,
            body,
            usage,
        });
        if let Some((branch, body)) = answer {
            let node = NodeId(id.0.clone());
            self.append(branch, node, body, Some(id.clone()), id.clone());
        }
        let call = self.calls.get(id).expect("closed calls were opened");
        if call.kind == DECIDE
            && outcome != Outcome::Ok
            && let Some(served) = call.parent.clone()
        {
            self.close(Reply::new(served, outcome));
        }
    }

    pub(crate) fn append(
        &mut self,
        branch: BranchName,
        id: NodeId,
        body: Value,
        answers: Option<CallId>,
        by: CallId,
    ) {
        let parent = self.branches[&branch].tip.clone();
        let node = Node {
            id,
            parent,
            body,
            answers,
        };
        self.emit(Event::NodeAppended { node, branch, by });
    }

    pub(crate) fn move_branch(&mut self, to: Move, by: Option<CallId>) -> Result<(), Refused> {
        if let Some(tip) = &to.tip
            && self.history.get(tip).is_none()
        {
            return Err(Refused::UnknownNode(tip.clone()));
        }
        let served = match self.branches.get(&to.branch) {
            Some(branch) => branch.serving.clone(),
            None if to.worker.is_some() => None,
            None => return Err(Refused::NoWorker(to.branch)),
        };
        let tip = to.tip.clone();
        self.emit(Event::BranchMoved {
            branch: to.branch,
            tip: to.tip,
            worker: to.worker,
            by,
        });
        if let Some(served) = served {
            self.cancel_off_path(&served, tip.as_ref());
        }
        Ok(())
    }

    fn cancel_off_path(&mut self, served: &CallId, tip: Option<&NodeId>) {
        let left: Vec<CallId> = self
            .calls
            .open_children(served)
            .filter(|call| {
                let from = call.from.as_ref();
                from.is_some_and(|from| !self.history.on_path(from, tip))
            })
            .map(|call| call.id.clone())
            .collect();
        for call in left {
            self.close(Reply::new(call, Outcome::Cancelled));
        }
    }

    pub(crate) fn settle(&mut self) {
        while let Some(next) = self
            .branches
            .values()
            .find_map(|branch| branch.next(|served| self.calls.is_quiet(served)))
        {
            match next {
                Next::Decide(serving) => self.open_decision(serving),
                Next::Close(served) => self.close(Reply::new(served, Outcome::Ok)),
            }
        }
    }

    fn open_decision(&mut self, serving: CallId) {
        let served = self.calls.get(&serving).expect("served calls exist");
        let until = self.position();
        let decision = Decision {
            branch: served.branch.clone(),
            serving: serving.clone(),
            since: self.branches[&served.branch].seen(),
            until,
        };
        let call = Call {
            id: CallId(format!("{serving}/decide@{until}")),
            kind: DECIDE.into(),
            branch: served.branch.clone(),
            parent: Some(serving),
            root: served.root.clone(),
            cause: None,
            from: None,
            trace: None,
            body: serde_json::to_value(decision).expect("a decision is plain data"),
            deadline: served.deadline,
        };
        self.emit(Event::CallOpened { call });
    }
}
