use std::collections::HashSet;

use serde_json::Value;

use crate::call::{BRANCH, DECIDE};
use crate::state::State;
use crate::{
    Action, Branch, BranchName, Call, CallId, Command, Decision, Event, Move, NewCall, Node,
    NodeId, Outcome, Refused, Time,
};

enum Step {
    Decide(Call),
    Close(Call),
}

impl State {
    pub fn run(&mut self, branch: &BranchName, command: Command) -> Result<(), Refused> {
        match command {
            Command::Act(action) => self.act(branch, action),
            Command::Decide { call, actions } => self.decide(branch, &call, actions),
            Command::Dispatched {
                call,
                attempt,
                executor,
            } => {
                if let Some(call) = self.held(branch, &call) {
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

    /// An action from outside addresses the branch it sends to or moves.
    fn act(&mut self, branch: &BranchName, action: Action) -> Result<(), Refused> {
        if let Action::Send(NewCall { branch: to, .. }) | Action::Move(Move { branch: to, .. }) =
            &action
            && to != branch
        {
            return Err(Refused::Misaddressed(branch.clone()));
        }
        self.action(branch, action, None)
    }

    /// A decide on a decision that is not open does nothing.
    fn decide(
        &mut self,
        branch: &BranchName,
        id: &CallId,
        actions: Vec<Action>,
    ) -> Result<(), Refused> {
        let deciding = self
            .branch(branch)
            .and_then(|branch| branch.deciding.clone());
        let Some(decision) = deciding.filter(|decision| &decision.id == id) else {
            return Ok(());
        };
        let body = serde_json::to_value(&actions).expect("actions are plain data");
        self.close(decision.clone(), Outcome::Ok, Some(body), None);
        for action in actions {
            self.action(branch, action, Some(&decision))?;
        }
        Ok(())
    }

    /// Applies `action` from `decision` on `branch`, or from outside when
    /// it is `None`.
    fn action(
        &mut self,
        branch: &BranchName,
        action: Action,
        decision: Option<&Call>,
    ) -> Result<(), Refused> {
        let by = decision.map(|decision| decision.id.clone());
        let maker = decision.map(|_| branch);
        match action {
            Action::Append { node, body } => {
                let by = by.ok_or(Refused::Outside)?;
                if self.history.get(&node).is_none() {
                    self.claim(&node.0)?;
                    self.append(branch, node, body, by);
                }
                Ok(())
            }
            Action::Move(to) => self.move_branch(to, by),
            Action::Call(new) => self.open_call(new, Some(maker.ok_or(Refused::Outside)?), true),
            Action::Send(new) => self.open_call(new, maker, false),
            Action::Close(close) => {
                if let Some(call) = self.held(branch, &close.call) {
                    self.close(call, close.outcome, close.body, close.attributes);
                }
                Ok(())
            }
        }
    }

    /// The open call `id` held by `branch`. Unknown and closed are the same.
    fn held(&self, branch: &BranchName, id: &CallId) -> Option<Call> {
        self.branch(branch)?.find(id).cloned()
    }

    /// A call `waits` under the call its maker serves, or is sent with that
    /// call as its cause.
    fn open_call(
        &mut self,
        new: NewCall,
        maker: Option<&BranchName>,
        waits: bool,
    ) -> Result<(), Refused> {
        if self.calls.contains(&new.id) {
            return Ok(());
        }
        self.claim(&new.id.0)?;
        let served = maker
            .and_then(|maker| self.branch(maker))
            .and_then(|maker| maker.serving.clone());
        let (parent, cause) = match waits {
            true => (served, None),
            false => (None, served.map(|served| served.id)),
        };
        self.check(&new, maker, parent.as_ref())?;
        let call = Call {
            deadline: clamp(new.deadline, parent.as_ref()),
            root: parent
                .as_ref()
                .map_or(&new.id, |parent| &parent.root)
                .clone(),
            parent: parent.map(|parent| parent.id),
            cause,
            maker: maker.cloned(),
            id: new.id,
            kind: new.kind,
            branch: new.branch,
            from: new.from,
            trace: new.trace,
        };
        self.emit(Event::CallOpened {
            call,
            body: new.body,
        });
        Ok(())
    }

    /// Ids: calls and nodes share one id space, and `/` is left to the ids
    /// the actor derives.
    fn claim(&self, id: &str) -> Result<(), Refused> {
        if id.contains('/') {
            return Err(Refused::Reserved(id.into()));
        }
        let taken = self.calls.contains(&CallId(id.into()))
            || self.history.get(&NodeId(id.into())).is_some();
        if taken {
            return Err(Refused::Taken(id.into()));
        }
        Ok(())
    }

    fn check(
        &self,
        new: &NewCall,
        maker: Option<&BranchName>,
        parent: Option<&Call>,
    ) -> Result<(), Refused> {
        if new.kind == DECIDE {
            return Err(Refused::OpensDecision);
        }
        if new.kind != BRANCH && maker.is_some_and(|maker| maker != &new.branch) {
            return Err(Refused::WorksElsewhere(new.id.clone()));
        }
        if self.branch(&new.branch).is_none() {
            return Err(Refused::UnknownBranch(new.branch.clone()));
        }
        if new.kind == BRANCH
            && let Some(parent) = parent
            && self.waits_on_itself(&new.branch, parent)
        {
            return Err(Refused::Cycle(new.id.clone()));
        }
        if let Some(from) = &new.from {
            let Some(maker) = maker else {
                return Err(Refused::Outside);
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
        Ok(())
    }

    /// Cycles: whether `target` serves `call` or a call above it, found by
    /// walking up the calls each maker serves.
    fn waits_on_itself(&self, target: &BranchName, call: &Call) -> bool {
        let Some(blocking) = self
            .branch(target)
            .and_then(|target| target.serving.as_ref())
        else {
            return false;
        };
        let mut above = Some(call);
        while let Some(call) = above {
            if call.id == blocking.id {
                return true;
            }
            let maker = call.parent.as_ref().and(call.maker.as_ref());
            above = maker
                .and_then(|maker| self.branch(maker))
                .and_then(|maker| maker.serving.as_ref());
        }
        false
    }

    /// One close: a call closes once, after the calls open under it.
    fn close(
        &mut self,
        call: Call,
        outcome: Outcome,
        body: Option<Value>,
        attributes: Option<Value>,
    ) {
        for under in self.open_under(&call) {
            self.emit(Event::CallClosed {
                call: under,
                outcome: Outcome::Cancelled,
                body: None,
                attributes: None,
            });
        }
        self.emit(Event::CallClosed {
            call: call.clone(),
            outcome,
            body,
            attributes,
        });
        self.fail_served(&call, outcome);
    }

    fn end(&mut self, call: Call, outcome: Outcome) {
        self.close(call, outcome, None, None);
    }

    /// Cascade: the calls open under `call`, innermost first, across
    /// branches.
    fn open_under(&self, call: &Call) -> Vec<Call> {
        let mut under = Vec::new();
        let Some(branch) = self.branch(&call.branch) else {
            return under;
        };
        for child in branch.under(&call.id) {
            under.extend(self.open_under(child));
            under.push(child.clone());
        }
        under
    }

    /// A decision that fails fails the call it serves with the same outcome.
    fn fail_served(&mut self, decision: &Call, outcome: Outcome) {
        if decision.kind == DECIDE
            && outcome != Outcome::Ok
            && let Some(served) = decision.parent.as_ref()
            && let Some(served) = self.held(&decision.branch, served)
        {
            self.end(served, outcome);
        }
    }

    fn append(&mut self, branch: &BranchName, id: NodeId, body: Value, by: CallId) {
        let parent = self.branches[branch].tip.clone();
        let node = Node { id, parent, body };
        let branch = branch.clone();
        self.emit(Event::NodeAppended { node, branch, by });
    }

    fn move_branch(&mut self, to: Move, by: Option<CallId>) -> Result<(), Refused> {
        if let Some(tip) = &to.tip
            && self.history.get(tip).is_none()
        {
            return Err(Refused::UnknownNode(tip.clone()));
        }
        if self.branch(&to.branch).is_none() && to.worker.is_none() {
            return Err(Refused::NoWorker(to.branch));
        }
        let branch = to.branch.clone();
        self.emit(Event::BranchMoved {
            branch: to.branch,
            tip: to.tip,
            worker: to.worker,
            by,
        });
        self.placement(&branch);
        Ok(())
    }

    /// Placement: the calls a branch holds that were made from nodes off
    /// its new path are cancelled.
    fn placement(&mut self, name: &BranchName) {
        let branch = &self.branches[name];
        let made_from: Vec<Call> = branch
            .open
            .iter()
            .filter(|call| call.from.is_some())
            .cloned()
            .collect();
        if made_from.is_empty() {
            return;
        }
        let path = self.history.path(branch.tip.as_ref());
        let on_path: HashSet<NodeId> = path.into_iter().map(|node| node.id.clone()).collect();
        for call in made_from {
            if !call
                .from
                .as_ref()
                .is_some_and(|from| on_path.contains(from))
                && let Some(call) = self.held(name, &call.id)
            {
                self.end(call, Outcome::Cancelled);
            }
        }
    }

    pub fn settle(&mut self) {
        while let Some(step) = self.branches.values().find_map(next_step) {
            match step {
                Step::Decide(served) => self.open_decision(served),
                Step::Close(served) => self.end(served, Outcome::Ok),
            }
        }
    }

    fn open_decision(&mut self, served: Call) {
        let until = self.position();
        let decision = Decision {
            branch: served.branch.clone(),
            serving: served.id.clone(),
            since: self.branches[&served.branch].since,
            until,
        };
        let call = Call {
            id: CallId(format!("{}/decide@{until}", served.id)),
            kind: DECIDE.into(),
            branch: served.branch,
            maker: None,
            parent: Some(served.id),
            root: served.root,
            cause: None,
            from: None,
            trace: None,
            deadline: served.deadline,
        };
        let body = serde_json::to_value(decision).expect("a decision is plain data");
        self.emit(Event::CallOpened { call, body });
    }
}

/// Lanes: nothing while a decision is open. Serving: an idle branch serves
/// its oldest waiting call. Quiet: a served call with nothing open under it
/// closes, unless a decision is due.
fn next_step(branch: &Branch) -> Option<Step> {
    if branch.deciding.is_some() {
        return None;
    }
    match &branch.serving {
        None => branch.mailbox.first().cloned().map(Step::Decide),
        Some(served) if branch.due => Some(Step::Decide(served.clone())),
        Some(served) if branch.under(&served.id).next().is_none() => {
            Some(Step::Close(served.clone()))
        }
        Some(_) => None,
    }
}

/// Deadlines: a call's deadline is never later than its parent's.
fn clamp(deadline: Option<Time>, parent: Option<&Call>) -> Option<Time> {
    let inherited = parent.and_then(|parent| parent.deadline);
    deadline.into_iter().chain(inherited).min()
}
