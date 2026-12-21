use std::collections::HashSet;

use serde_json::{Value, json};

use crate::call::{BRANCH, DECIDE};
use crate::ids::decision_id;
use crate::work::{Work, children};
use crate::{
    Action, Branch, BranchName, Call, CallId, Close, Command, Error, Event, Fork, Id, NewCall,
    Node, NodeId, Outcome, Refused, Reset,
};

impl<E> Work<'_, E> {
    pub fn run(&mut self, branch: &BranchName, command: Command) -> Result<(), Error<E>> {
        match command {
            Command::Act(action) => {
                self.look_up(makes(&action).into_iter().collect())?;
                self.action(branch, action, None)
            }
            Command::Decide {
                call,
                actions,
                state,
            } => self.decide(branch, &call, actions, state),
            Command::Dispatched { call, attempt } => {
                if let Some(call) = self.held(branch, &call)? {
                    self.emit(Event::CallDispatched {
                        at: self.at(),
                        call,
                        attempt,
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
        state: Option<Value>,
    ) -> Result<(), Error<E>> {
        let decision = self
            .branch(branch)?
            .and_then(|branch| branch.decision.clone());
        let Some(decision) = decision.filter(|decision| &decision.id == id) else {
            return Ok(());
        };
        self.look_up(actions.iter().filter_map(makes).collect())?;
        self.close(decision.clone(), Outcome::Ok, state, None, Some(id))?;
        for action in actions {
            self.action(branch, action, Some(&decision))?;
        }
        Ok(())
    }

    fn action(
        &mut self,
        branch: &BranchName,
        action: Action,
        decision: Option<&Call>,
    ) -> Result<(), Error<E>> {
        match decision {
            Some(_) => from_decision(branch, &action)?,
            None => from_outside(branch, &action)?,
        }
        // Making a node or call whose id exists already, in the store or
        // earlier in this command, does nothing, so retries are safe.
        if makes(&action).is_some_and(|id| self.exists(id)) {
            return Ok(());
        }
        let by = decision.map(|decision| decision.id.clone());
        let maker = decision.map(|_| branch);
        match action {
            Action::Append { node, body } => {
                let Some(by) = by else {
                    return Err(Refused::DecisionOnly.into());
                };
                self.append(branch, node, body, by)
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

    /// The open call `id` on `branch`, or `None` if it is closed or unknown.
    fn held(&mut self, branch: &BranchName, id: &CallId) -> Result<Option<Call>, Error<E>> {
        let Some(branch) = self.branch(branch)? else {
            return Ok(None);
        };
        let held = branch.current.iter().chain(&branch.queue);
        let mut held = held.chain(&branch.decision).chain(&branch.open);
        Ok(held.find(|call| &call.id == id).cloned())
    }

    /// The branch `name`, refused if it was never forked.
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

    /// A call waits under the request its maker is working on. A send
    /// starts its own tree, with that request as its cause.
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
        let (parent, cause) = if waits {
            let current = current.ok_or_else(|| Refused::Idle(new.id.clone()))?;
            (Some(current), None)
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
        // The parent is the maker's current request, so it works on the
        // maker.
        if let Some(parent) = &parent
            && new.kind == BRANCH
            && self.waits_on(&new.branch, &parent.branch)?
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

    /// Whether `target` waits on `waiter`, directly or through other
    /// branches. A branch waits on the branches of its open branch calls,
    /// not counting sends.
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

    /// Closes `call` after cancelling every open call under it. A call
    /// closes only once. If the worker can't decide, the branch's current
    /// request fails too, with the decision's body.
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
            body: body.clone(),
            attributes,
            by: by.cloned(),
        })?;
        if call.kind == DECIDE
            && outcome != Outcome::Ok
            && let Some(request) = &call.parent
            && let Some(request) = self.held(&call.branch, request)?
        {
            self.close(request, outcome, body, None, by)?;
        }
        Ok(())
    }

    /// Cancels every open call under `call`, innermost first, on any
    /// branch.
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
        if let Some(branch) = self.branch(&fork.branch)? {
            // A branch already at the fork's tip, with its worker, is what
            // the fork makes, so retries are safe.
            if branch.tip == fork.tip && branch.worker == fork.worker {
                return Ok(());
            }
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

    /// Cancels the open calls on branch `name` that were made from nodes no
    /// longer on its path. It walks back only as far as the shallowest of
    /// those nodes.
    fn cancel_off_path(&mut self, name: &BranchName, by: Option<&CallId>) -> Result<(), Error<E>> {
        let branch = self.existing_branch(name)?;
        let tip = branch.tip.clone();
        let made_from: Vec<(CallId, NodeId)> = branch
            .open
            .iter()
            .filter_map(|call| Some((call.id.clone(), call.from.clone()?)))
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
        for (id, from) in made_from {
            if !path.contains(&from)
                && let Some(call) = self.held(name, &id)?
            {
                self.close(call, Outcome::Cancelled, None, None, by)?;
            }
        }
        Ok(())
    }

    /// Opens a decision on each branch this command touched that needs one.
    /// No other branch changed, so no other can need one.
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
        let since = self.existing_branch(&request.branch)?.since;
        let body = json!({
            "branch": request.branch.0,
            "current": request.id.0,
            "since": since,
            "until": until,
        });
        let mut step = 0;
        let id = loop {
            let id = decision_id(until, step);
            self.look_up(vec![Id::from(&id)])?;
            if !self.exists(&id) {
                break id;
            }
            step += 1;
        };
        let call = Call {
            id,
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
        self.emit(Event::CallOpened {
            at: self.at(),
            call,
            body,
        })
    }
}

/// The request a branch should open a decision for next, if any. A branch
/// has at most one open decision. An idle branch starts on its oldest
/// waiting request. A busy branch decides again when something new
/// happened for it.
fn next_decision(branch: &Branch) -> Option<Call> {
    match (&branch.decision, &branch.current) {
        (Some(_), _) => None,
        (None, None) => branch.queue.first().cloned(),
        (None, Some(current)) => branch.due.then(|| current.clone()),
    }
}

/// A decision cannot open a decide call, and only its branch calls can
/// work on another branch.
fn from_decision(branch: &BranchName, action: &Action) -> Result<(), Refused> {
    match action {
        Action::Call(new) | Action::Send(new) if new.kind == DECIDE => Err(Refused::OpensDecision),
        Action::Call(new) | Action::Send(new) if new.kind != BRANCH && &new.branch != branch => {
            Err(Refused::WorksElsewhere(new.id.clone()))
        }
        _ => Ok(()),
    }
}

/// From outside, nothing can append, call or open a decide call, and an
/// action must be for the branch the command was sent to.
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
