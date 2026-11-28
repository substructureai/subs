use std::collections::HashSet;

use serde_json::Value;

use crate::call::{BRANCH, DECIDE};
use crate::{
    Actor, Branch, BranchName, Call, CallId, Decision, Event, Move, NewCall, Node, NodeId, Outcome,
    Refused, Reply, Time,
};

enum Step {
    Decide(CallId),
    Close(CallId),
}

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
        let call = Call {
            deadline: clamp(new.deadline, parent),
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

    /// Ids: calls and nodes share one id space, and `/` is left to the ids
    /// the actor derives.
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

    fn check(&self, new: &NewCall, parent: Option<&Call>) -> Result<(), Refused> {
        if new.kind == DECIDE {
            return Err(Refused::OpensDecision);
        }
        let Some(branch) = self.branches.get(&new.branch) else {
            return Err(Refused::UnknownBranch(new.branch.clone()));
        };
        if new.kind == BRANCH
            && let (Some(served), Some(parent)) = (&branch.serving, parent)
            && self
                .calls
                .lineage(&parent.id)
                .any(|call| &call.id == served)
        {
            return Err(Refused::Cycle(new.id.clone()));
        }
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
            && let Some(node) = new.from.as_ref().or(branch.tip.as_ref())
            && let Some(call) = self.unanswered(node)
        {
            return Err(Refused::Unanswered(call.clone()));
        }
        Ok(())
    }

    /// Unanswered calls: the oldest call made from a node on the path to
    /// `node` that has no answer on that path. Guarded kinds need none.
    pub fn unanswered(&self, node: &NodeId) -> Option<&CallId> {
        let path = self.history.path(Some(node));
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
            .find(|id| !answered.contains(id))
    }

    /// One close: a call closes once, after the calls open under it.
    pub(crate) fn close(&mut self, reply: Reply) {
        if !self.calls.is_open(&reply.call) {
            return;
        }
        self.cascade(&reply.call);
        let id = reply.call.clone();
        let answer = match (self.calls.answered_on(&id), &reply.body) {
            (Some(branch), Some(body)) => Some((branch.clone(), body.clone())),
            _ => None,
        };
        let outcome = reply.outcome;
        self.emit(Event::CallClosed {
            call: reply.call,
            outcome,
            body: reply.body,
            usage: reply.usage,
        });
        if let Some((branch, body)) = answer {
            self.append(
                branch,
                NodeId(id.0.clone()),
                body,
                Some(id.clone()),
                id.clone(),
            );
        }
        self.fail_served(&id, outcome);
    }

    /// Cascade: the calls open under `id` are cancelled, innermost first.
    fn cascade(&mut self, id: &CallId) {
        for under in self.calls.open_under(id) {
            self.emit(Event::CallClosed {
                call: under,
                outcome: Outcome::Cancelled,
                body: None,
                usage: None,
            });
        }
    }

    /// A decision that fails fails the call it serves with the same outcome.
    fn fail_served(&mut self, id: &CallId, outcome: Outcome) {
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
            self.placement(&served, tip.as_ref());
        }
        Ok(())
    }

    /// Placement: calls made from nodes that left the branch's path are
    /// cancelled.
    fn placement(&mut self, served: &CallId, tip: Option<&NodeId>) {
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
        while let Some(step) = self
            .branches
            .values()
            .find_map(|branch| self.next_step(branch))
        {
            match step {
                Step::Decide(served) => self.open_decision(served),
                Step::Close(served) => self.close(Reply::new(served, Outcome::Ok)),
            }
        }
    }

    /// Lanes: nothing while a decision is open. Serving: an idle branch
    /// serves its oldest waiting call. Quiet: a served call with nothing
    /// open under it closes, unless a decision is due.
    fn next_step(&self, branch: &Branch) -> Option<Step> {
        if branch.deciding.is_some() {
            return None;
        }
        match &branch.serving {
            None => branch.mailbox.first().cloned().map(Step::Decide),
            Some(served) if branch.decision_due => Some(Step::Decide(served.clone())),
            Some(served) if self.calls.is_quiet(served) => Some(Step::Close(served.clone())),
            Some(_) => None,
        }
    }

    fn open_decision(&mut self, served: CallId) {
        let call = self.calls.get(&served).expect("served calls exist");
        let until = self.position();
        let decision = Decision {
            branch: call.branch.clone(),
            serving: served.clone(),
            since: self.branches[&call.branch].decided_at,
            until,
        };
        let call = Call {
            id: CallId(format!("{served}/decide@{until}")),
            kind: DECIDE.into(),
            branch: call.branch.clone(),
            parent: Some(served),
            root: call.root.clone(),
            cause: None,
            from: None,
            trace: None,
            body: serde_json::to_value(decision).expect("a decision is plain data"),
            deadline: call.deadline,
        };
        self.emit(Event::CallOpened { call });
    }
}

/// Deadlines: a call's deadline is never later than its parent's.
fn clamp(deadline: Option<Time>, parent: Option<&Call>) -> Option<Time> {
    let inherited = parent.and_then(|parent| parent.deadline);
    deadline.into_iter().chain(inherited).min()
}
