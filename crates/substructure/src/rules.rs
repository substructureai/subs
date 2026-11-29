use std::collections::HashSet;
use std::slice;

use serde_json::Value;

use crate::call::{BRANCH, DECIDE};
use crate::ids::decision_id;
use crate::work::{Work, find, under};
use crate::{
    Action, Branch, BranchName, Call, CallId, Command, Decision, Error, Event, Fork, Id, NewCall,
    Node, NodeId, Outcome, Refused, Reset, Time,
};

enum Step {
    Decide(Call),
    Close(Call),
}

impl<E> Work<'_, E> {
    pub fn run(&mut self, branch: &BranchName, command: Command) -> Result<(), Error<E>> {
        match command {
            Command::Act(action) => {
                self.look_up(made(slice::from_ref(&action)))?;
                self.act(branch, action)
            }
            Command::Decide { call, actions } => self.decide(branch, &call, actions),
            Command::Dispatched {
                call,
                attempt,
                executor,
            } => match self.held(branch, &call)? {
                Some(call) => self.emit(Event::CallDispatched {
                    at: self.at(),
                    call,
                    attempt,
                    executor,
                }),
                None => Ok(()),
            },
        }
    }

    /// An action from outside addresses the branch it works on.
    fn act(&mut self, branch: &BranchName, action: Action) -> Result<(), Error<E>> {
        if let Action::Send(NewCall { branch: to, .. })
        | Action::Fork(Fork { branch: to, .. })
        | Action::Reset(Reset { branch: to, .. }) = &action
            && to != branch
        {
            return Err(Refused::Misaddressed(branch.clone()).into());
        }
        self.action(branch, action, None)
    }

    /// A decide on a decision that is not open does nothing.
    fn decide(
        &mut self,
        branch: &BranchName,
        id: &CallId,
        actions: Vec<Action>,
    ) -> Result<(), Error<E>> {
        let deciding = self
            .branch(branch)?
            .and_then(|branch| branch.deciding.clone());
        let Some(decision) = deciding.filter(|decision| &decision.id == id) else {
            return Ok(());
        };
        self.look_up(made(&actions))?;
        let body = serde_json::to_value(&actions).expect("actions are plain data");
        self.close(decision.clone(), Outcome::Ok, Some(body), None, Some(id))?;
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
    ) -> Result<(), Error<E>> {
        let by = decision.map(|decision| decision.id.clone());
        let maker = decision.map(|_| branch);
        match action {
            Action::Append { node, body } => {
                let by = by.ok_or(Refused::Outside)?;
                if self.exists(&node) {
                    return Ok(());
                }
                self.append(branch, node, body, by)
            }
            Action::Fork(fork) => self.fork(fork, by),
            Action::Reset(reset) => self.reset(reset, by),
            Action::Call(new) => self.open_call(new, Some(maker.ok_or(Refused::Outside)?), true),
            Action::Send(new) => self.open_call(new, maker, false),
            Action::Close(close) => match self.held(branch, &close.call)? {
                Some(call) => {
                    let by = by.as_ref();
                    self.close(call, close.outcome, close.body, close.attributes, by)
                }
                None => Ok(()),
            },
        }
    }

    /// The open call `id` held by `branch`. Unknown and closed are the same.
    fn held(&mut self, branch: &BranchName, id: &CallId) -> Result<Option<Call>, Error<E>> {
        let branch = self.branch(branch)?;
        Ok(branch.and_then(|branch| find(branch, id)).cloned())
    }

    fn serving(&mut self, branch: &BranchName) -> Result<Option<Call>, Error<E>> {
        let branch = self.branch(branch)?;
        Ok(branch.and_then(|branch| branch.serving.clone()))
    }

    /// A call `waits` under the call its maker serves, or is sent with that
    /// call as its cause.
    fn open_call(
        &mut self,
        new: NewCall,
        maker: Option<&BranchName>,
        waits: bool,
    ) -> Result<(), Error<E>> {
        if self.exists(&new.id) {
            return Ok(());
        }
        let served = match maker {
            Some(maker) => self.serving(maker)?,
            None => None,
        };
        let (parent, cause) = match waits {
            true if served.is_none() => return Err(Refused::NotServing(new.id).into()),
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
            at: self.at(),
            call,
            body: new.body,
        })
    }

    fn check(
        &mut self,
        new: &NewCall,
        maker: Option<&BranchName>,
        parent: Option<&Call>,
    ) -> Result<(), Error<E>> {
        if new.kind == DECIDE {
            return Err(Refused::OpensDecision.into());
        }
        if new.kind != BRANCH && maker.is_some_and(|maker| maker != &new.branch) {
            return Err(Refused::WorksElsewhere(new.id.clone()).into());
        }
        if let Some(from) = &new.from
            && !self.on_path(from, maker)?
        {
            return Err(Refused::OffPath(from.clone()).into());
        }
        if self.branch(&new.branch)?.is_none() {
            return Err(Refused::UnknownBranch(new.branch.clone()).into());
        }
        if new.kind == BRANCH
            && parent.is_some()
            && let Some(maker) = maker
            && self.waits_on(&new.branch, maker)?
        {
            return Err(Refused::Cycle(new.id.clone()).into());
        }
        Ok(())
    }

    /// Whether `node` is on the path of `branch`, walking back from its tip
    /// to the node's depth.
    fn on_path(&mut self, node: &NodeId, branch: Option<&BranchName>) -> Result<bool, Error<E>> {
        let Some(branch) = branch else {
            return Ok(false);
        };
        let tip = self.branch(branch)?.and_then(|branch| branch.tip.clone());
        if tip.as_ref() == Some(node) {
            return Ok(true);
        }
        let Some(node) = self.node(node)? else {
            return Ok(false);
        };
        Ok(self.back_to(tip.as_ref(), node.depth)?.contains(&node.id))
    }

    /// Cycles: whether `target` waits on `waiter`, directly or through
    /// other branches. A branch waits on the branches its open branch calls
    /// wait on.
    fn waits_on(&mut self, target: &BranchName, waiter: &BranchName) -> Result<bool, Error<E>> {
        let mut seen = HashSet::new();
        let mut next = vec![target.clone()];
        while let Some(branch) = next.pop() {
            if &branch == waiter {
                return Ok(true);
            }
            if !seen.insert(branch.clone()) {
                continue;
            }
            let Some(branch) = self.branch(&branch)? else {
                continue;
            };
            let waiting = branch
                .open
                .iter()
                .filter(|call| call.kind == BRANCH && call.parent.is_some());
            next.extend(waiting.map(|call| call.branch.clone()));
        }
        Ok(false)
    }

    /// One close: a call closes once, after the calls open under it.
    fn close(
        &mut self,
        call: Call,
        outcome: Outcome,
        body: Option<Value>,
        attributes: Option<Value>,
        by: Option<&CallId>,
    ) -> Result<(), Error<E>> {
        for under in self.open_under(&call)? {
            self.emit(Event::CallClosed {
                at: self.at(),
                call: under,
                outcome: Outcome::Cancelled,
                body: None,
                attributes: None,
                by: by.cloned(),
            })?;
        }
        self.emit(Event::CallClosed {
            at: self.at(),
            call: call.clone(),
            outcome,
            body,
            attributes,
            by: by.cloned(),
        })?;
        self.fail_served(&call, outcome, by)
    }

    /// Cascade: the calls open under `call`, innermost first, across
    /// branches.
    fn open_under(&mut self, call: &Call) -> Result<Vec<Call>, Error<E>> {
        let branch = self.branch(&call.branch)?;
        let made: Vec<Call> = branch.map_or(Vec::new(), |branch| {
            under(branch, &call.id).cloned().collect()
        });
        let mut under = Vec::new();
        for child in made {
            under.extend(self.open_under(&child)?);
            under.push(child);
        }
        Ok(under)
    }

    /// A decision that fails fails the call it serves with the same outcome.
    fn fail_served(
        &mut self,
        decision: &Call,
        outcome: Outcome,
        by: Option<&CallId>,
    ) -> Result<(), Error<E>> {
        if decision.kind == DECIDE
            && outcome != Outcome::Ok
            && let Some(served) = &decision.parent
            && let Some(served) = self.held(&decision.branch, served)?
        {
            self.close(served, outcome, None, None, by)?;
        }
        Ok(())
    }

    fn append(
        &mut self,
        branch: &BranchName,
        id: NodeId,
        body: Value,
        by: CallId,
    ) -> Result<(), Error<E>> {
        let parent = self.branch(branch)?.and_then(|branch| branch.tip.clone());
        let depth = match &parent {
            Some(parent) => self.node(parent)?.map_or(0, |parent| parent.depth + 1),
            None => 0,
        };
        self.emit(Event::NodeAppended {
            at: self.at(),
            node: Node {
                id,
                parent,
                body,
                depth,
            },
            branch: branch.clone(),
            by,
        })
    }

    fn fork(&mut self, fork: Fork, by: Option<CallId>) -> Result<(), Error<E>> {
        self.known_node(fork.at.as_ref())?;
        if self.branch(&fork.branch)?.is_some() {
            return Err(Refused::Exists(fork.branch).into());
        }
        self.emit(Event::BranchForked {
            at: self.at(),
            branch: fork.branch,
            tip: fork.at,
            worker: fork.worker,
            by,
        })
    }

    fn reset(&mut self, reset: Reset, by: Option<CallId>) -> Result<(), Error<E>> {
        self.known_node(reset.to.as_ref())?;
        if self.branch(&reset.branch)?.is_none() {
            return Err(Refused::UnknownBranch(reset.branch).into());
        }
        let branch = reset.branch.clone();
        self.emit(Event::BranchReset {
            at: self.at(),
            branch: reset.branch,
            tip: reset.to,
            by: by.clone(),
        })?;
        self.placement(&branch, by.as_ref())
    }

    fn known_node(&mut self, node: Option<&NodeId>) -> Result<(), Error<E>> {
        match node {
            Some(node) if self.node(node)?.is_none() => {
                Err(Refused::UnknownNode(node.clone()).into())
            }
            _ => Ok(()),
        }
    }

    /// Placement: the calls a branch holds that were made from nodes off
    /// its new path are cancelled. It walks back only as far as the
    /// shallowest of those nodes.
    fn placement(&mut self, name: &BranchName, by: Option<&CallId>) -> Result<(), Error<E>> {
        let Some(branch) = self.branch(name)? else {
            return Ok(());
        };
        let tip = branch.tip.clone();
        let made_from: Vec<(Call, NodeId)> = branch
            .open
            .iter()
            .filter_map(|call| Some((call.clone(), call.from.clone()?)))
            .collect();
        if made_from.is_empty() {
            return Ok(());
        }
        let mut shallowest = usize::MAX;
        for (_, from) in &made_from {
            if let Some(from) = self.node(from)? {
                shallowest = shallowest.min(from.depth);
            }
        }
        let path = self.back_to(tip.as_ref(), shallowest)?;
        for (call, from) in made_from {
            if !path.contains(&from)
                && let Some(call) = self.held(name, &call.id)?
            {
                self.close(call, Outcome::Cancelled, None, None, by)?;
            }
        }
        Ok(())
    }

    /// Settles the branches in the working set; no other branch changed.
    pub fn settle(&mut self) -> Result<(), Error<E>> {
        while let Some(step) = self.next_step() {
            match step {
                Step::Decide(served) => self.open_decision(served)?,
                Step::Close(served) => self.close(served, Outcome::Ok, None, None, None)?,
            }
        }
        Ok(())
    }

    fn next_step(&self) -> Option<Step> {
        self.loaded().find_map(next_step)
    }

    fn open_decision(&mut self, served: Call) -> Result<(), Error<E>> {
        let until = self.position();
        let since = self
            .branch(&served.branch)?
            .map_or(0, |branch| branch.since);
        let decision = Decision {
            branch: served.branch.clone(),
            serving: served.id.clone(),
            since,
            until,
        };
        let call = Call {
            id: decision_id(until),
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
        self.emit(Event::CallOpened {
            at: self.at(),
            call,
            body,
        })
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
        Some(served) if under(branch, &served.id).next().is_none() => {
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

/// Ids: calls and nodes share one id space, and making one that exists
/// does nothing. These are the ids `actions` would make.
fn made(actions: &[Action]) -> Vec<Id> {
    let made = actions.iter().filter_map(|action| match action {
        Action::Append { node, .. } => Some(Id::from(node)),
        Action::Call(new) | Action::Send(new) => Some(Id::from(&new.id)),
        Action::Fork(_) | Action::Reset(_) | Action::Close(_) => None,
    });
    made.collect()
}
