use std::collections::HashSet;

use serde_json::Value;

use crate::call::{BRANCH, DECIDE};
use crate::ids::decision_id;
use crate::work::{Work, children, find};
use crate::{
    Action, Branch, BranchName, Call, CallId, Close, Command, Decision, Error, Event, Fork, Id,
    NewCall, Node, NodeId, Outcome, Refused, Reset,
};

impl<E> Work<'_, E> {
    pub fn run(&mut self, branch: &BranchName, command: Command) -> Result<(), Error<E>> {
        match command {
            Command::Act(action) => {
                self.look_up(makes(&action).into_iter().collect())?;
                self.action(branch, action, None)
            }
            Command::Decide { call, actions } => self.decide(branch, &call, actions),
            Command::Dispatched {
                call,
                attempt,
                executor,
            } => {
                if let Some(call) = self.held(branch, &call)? {
                    self.emit(Event::CallDispatched {
                        at: self.at(),
                        call,
                        attempt,
                        executor,
                    })?;
                }
                Ok(())
            }
        }
    }

    /// A decide on a decision that is not open does nothing.
    fn decide(
        &mut self,
        branch: &BranchName,
        id: &CallId,
        actions: Vec<Action>,
    ) -> Result<(), Error<E>> {
        let decision = self
            .branch(branch)?
            .and_then(|branch| branch.decision.clone());
        let Some(decision) = decision.filter(|decision| &decision.id == id) else {
            return Ok(());
        };
        self.look_up(actions.iter().filter_map(makes).collect())?;
        let body = serde_json::to_value(&actions).expect("actions are plain data");
        self.close(decision.clone(), Outcome::Ok, Some(body), None, Some(id))?;
        for action in actions {
            self.action(branch, action, Some(&decision))?;
        }
        Ok(())
    }

    /// Applies `action` on `branch`, from its open `decision` or from
    /// outside.
    fn action(
        &mut self,
        branch: &BranchName,
        action: Action,
        decision: Option<&Call>,
    ) -> Result<(), Error<E>> {
        allowed(branch, &action, decision.is_some())?;
        if self.repeats(&action) {
            return Ok(());
        }
        let by = decision.map(|decision| decision.id.clone());
        let maker = decision.map(|_| branch);
        match action {
            Action::Append { node, body } => {
                self.append(branch, node, body, by.expect("only decisions append"))
            }
            Action::Fork(fork) => self.fork(fork, by),
            Action::Reset(reset) => self.reset(reset, by),
            Action::Call(new) => self.open(new, maker, true),
            Action::Send(new) => self.open(new, maker, false),
            Action::Close(Close {
                call,
                outcome,
                body,
                attributes,
            }) => {
                if let Some(call) = self.held(branch, &call)? {
                    self.close(call, outcome, body, attributes, by.as_ref())?;
                }
                Ok(())
            }
        }
    }

    /// Repeats: making a node or call whose id exists, in the store or
    /// earlier in the command, does nothing.
    fn repeats(&self, action: &Action) -> bool {
        makes(action).is_some_and(|id| self.exists(id))
    }

    /// The open call `id` held by `branch`. Unknown and closed are the same.
    fn held(&mut self, branch: &BranchName, id: &CallId) -> Result<Option<Call>, Error<E>> {
        let branch = self.branch(branch)?;
        Ok(branch.and_then(|branch| find(branch, id)).cloned())
    }

    /// Branches exist once forked.
    fn existing_branch(&mut self, name: &BranchName) -> Result<&Branch, Error<E>> {
        let branch = self.branch(name)?;
        branch.ok_or_else(|| Refused::UnknownBranch(name.clone()).into())
    }

    fn known_node(&mut self, node: Option<&NodeId>) -> Result<(), Error<E>> {
        if let Some(node) = node
            && self.node(node)?.is_none()
        {
            return Err(Refused::UnknownNode(node.clone()).into());
        }
        Ok(())
    }

    /// A call waits under what its maker serves; a send starts its own
    /// tree, with that as its cause.
    fn open(
        &mut self,
        new: NewCall,
        maker: Option<&BranchName>,
        waits: bool,
    ) -> Result<(), Error<E>> {
        let current = match maker {
            Some(maker) => self.existing_branch(maker)?.current.clone(),
            None => None,
        };
        if waits && current.is_none() {
            return Err(Refused::Idle(new.id).into());
        }
        let (parent, cause) = if waits {
            (current, None)
        } else {
            (None, current.map(|current| current.id))
        };
        self.existing_branch(&new.branch)?;
        if let Some(from) = &new.from {
            let on_path = match maker {
                Some(maker) => self.on_path(from, maker)?,
                None => false,
            };
            if !on_path {
                return Err(Refused::OffPath(from.clone()).into());
            }
        }
        if waits
            && new.kind == BRANCH
            && let Some(maker) = maker
            && self.waits_on(&new.branch, maker)?
        {
            return Err(Refused::Cycle(new.id).into());
        }
        let call = Call {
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
            deadline: new.deadline,
        };
        self.emit(Event::CallOpened {
            at: self.at(),
            call,
            body: new.body,
        })
    }

    /// Whether `node` is on the path of `branch`, walking back from its tip
    /// to the node's depth.
    fn on_path(&mut self, node: &NodeId, branch: &BranchName) -> Result<bool, Error<E>> {
        let tip = self.existing_branch(branch)?.tip.clone();
        if tip.as_ref() == Some(node) {
            return Ok(true);
        }
        let Some(node) = self.node(node)? else {
            return Ok(false);
        };
        Ok(self.back_to(tip.as_ref(), node.depth)?.contains(&node.id))
    }

    /// No waiting on yourself: whether `target` waits on `waiter`,
    /// directly or through other branches. A branch waits on the targets
    /// of the branch calls it holds open.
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

    /// One close: a call closes once, after its cascade. A failed decision
    /// fails what it serves.
    fn close(
        &mut self,
        call: Call,
        outcome: Outcome,
        body: Option<Value>,
        attributes: Option<Value>,
        by: Option<&CallId>,
    ) -> Result<(), Error<E>> {
        self.cancel_children(&call, by)?;
        self.emit(Event::CallClosed {
            at: self.at(),
            call: call.clone(),
            outcome,
            body,
            attributes,
            by: by.cloned(),
        })?;
        if call.kind == DECIDE
            && outcome != Outcome::Ok
            && let Some(request) = &call.parent
            && let Some(request) = self.held(&call.branch, request)?
        {
            self.close(request, outcome, None, None, by)?;
        }
        Ok(())
    }

    /// Cascade: the calls open under `call` are cancelled, innermost first,
    /// across branches.
    fn cancel_children(&mut self, call: &Call, by: Option<&CallId>) -> Result<(), Error<E>> {
        let branch = self.branch(&call.branch)?;
        let made: Vec<Call> = branch.map_or(Vec::new(), |branch| {
            children(branch, &call.id).cloned().collect()
        });
        for child in made {
            self.cancel_children(&child, by)?;
            self.emit(Event::CallClosed {
                at: self.at(),
                call: child,
                outcome: Outcome::Cancelled,
                body: None,
                attributes: None,
                by: by.cloned(),
            })?;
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
        let parent = self.existing_branch(branch)?.tip.clone();
        let depth = match &parent {
            Some(parent) => self.node(parent)?.map_or(0, |parent| parent.depth + 1),
            None => 0,
        };
        let node = Node {
            id,
            parent,
            body,
            depth,
        };
        self.emit(Event::NodeAppended {
            at: self.at(),
            node,
            branch: branch.clone(),
            by,
        })
    }

    fn fork(&mut self, fork: Fork, by: Option<CallId>) -> Result<(), Error<E>> {
        self.known_node(fork.tip.as_ref())?;
        if self.branch(&fork.branch)?.is_some() {
            return Err(Refused::BranchExists(fork.branch).into());
        }
        self.emit(Event::BranchForked {
            at: self.at(),
            branch: fork.branch,
            tip: fork.tip,
            worker: fork.worker,
            by,
        })
    }

    fn reset(&mut self, reset: Reset, by: Option<CallId>) -> Result<(), Error<E>> {
        self.known_node(reset.tip.as_ref())?;
        self.existing_branch(&reset.branch)?;
        self.emit(Event::BranchReset {
            at: self.at(),
            branch: reset.branch.clone(),
            tip: reset.tip,
            by: by.clone(),
        })?;
        self.cancel_off_path(&reset.branch, by.as_ref())
    }

    /// Placement: the calls a branch holds that were made from nodes off
    /// its new path are cancelled. It walks back only as far as the
    /// shallowest of those nodes.
    fn cancel_off_path(&mut self, name: &BranchName, by: Option<&CallId>) -> Result<(), Error<E>> {
        let branch = self.existing_branch(name)?;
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

    /// Opens a decision on every branch in the working set that needs one;
    /// no other branch changed.
    pub fn open_decisions(&mut self) -> Result<(), Error<E>> {
        loop {
            let Some(request) = self.loaded().find_map(next_decision) else {
                return Ok(());
            };
            self.open_decision(request)?;
        }
    }

    fn open_decision(&mut self, request: Call) -> Result<(), Error<E>> {
        let until = self.position();
        let decision = Decision {
            branch: request.branch.clone(),
            current: request.id.clone(),
            since: self.existing_branch(&request.branch)?.since,
            until,
        };
        let call = Call {
            id: decision_id(until),
            kind: DECIDE.into(),
            branch: request.branch,
            maker: None,
            parent: Some(request.id),
            root: request.root,
            cause: None,
            from: None,
            trace: None,
            deadline: None,
        };
        let body = serde_json::to_value(decision).expect("a decision is plain data");
        self.emit(Event::CallOpened {
            at: self.at(),
            call,
            body,
        })
    }
}

/// The call a branch decides about next. Lanes: none while a decision is
/// open. Serving: an idle branch serves its oldest waiting call. Due: a
/// serving branch decides again when there is news for it.
fn next_decision(branch: &Branch) -> Option<Call> {
    match (&branch.decision, &branch.current) {
        (Some(_), _) => None,
        (None, None) => branch.queue.first().cloned(),
        (None, Some(current)) => branch.due.then(|| current.clone()),
    }
}

/// Who may do what.
fn allowed(branch: &BranchName, action: &Action, by_decision: bool) -> Result<(), Refused> {
    if by_decision {
        from_decision(branch, action)
    } else {
        from_outside(branch, action)
    }
}

/// Only the actor opens decisions, and a decision's calls other than branch
/// calls work on its branch.
fn from_decision(branch: &BranchName, action: &Action) -> Result<(), Refused> {
    match action {
        Action::Call(new) | Action::Send(new) if new.kind == DECIDE => Err(Refused::OpensDecision),
        Action::Call(new) | Action::Send(new) if new.kind != BRANCH && &new.branch != branch => {
            Err(Refused::WorksElsewhere(new.id.clone()))
        }
        _ => Ok(()),
    }
}

/// Only a branch's own decision appends or calls, only the actor opens
/// decisions, and an action from outside works on the branch it addresses.
fn from_outside(branch: &BranchName, action: &Action) -> Result<(), Refused> {
    let addressed = match action {
        Action::Append { .. } | Action::Call(_) => return Err(Refused::DecisionOnly),
        Action::Send(new) if new.kind == DECIDE => return Err(Refused::OpensDecision),
        Action::Send(new) => &new.branch,
        Action::Fork(fork) => &fork.branch,
        Action::Reset(reset) => &reset.branch,
        Action::Close(_) => branch,
    };
    if addressed != branch {
        return Err(Refused::Misaddressed(branch.clone()));
    }
    Ok(())
}

/// The id an action makes, in the one space calls and nodes share.
fn makes(action: &Action) -> Option<Id> {
    match action {
        Action::Append { node, .. } => Some(Id::from(node)),
        Action::Call(new) | Action::Send(new) => Some(Id::from(&new.id)),
        Action::Fork(_) | Action::Reset(_) | Action::Close(_) => None,
    }
}
