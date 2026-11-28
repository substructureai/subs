use crate::{
    Actor, Branch, BranchName, Call, CallId, Event, Fact, Node, NodeId, Outcome, Position,
};

impl Actor {
    pub fn path(&self, node: &NodeId) -> Vec<&Node> {
        self.history.path(Some(node))
    }

    pub fn branch(&self, name: &BranchName) -> Option<&Branch> {
        self.branches.get(name)
    }

    pub fn branches(&self) -> impl Iterator<Item = (&BranchName, &Branch)> {
        self.branches.iter()
    }

    /// Every open call, oldest first.
    pub fn open_calls(&self) -> impl Iterator<Item = &Call> {
        self.calls.open_calls()
    }

    /// The calls open on `branch`, oldest first.
    pub fn open(&self, branch: &BranchName) -> Vec<&Call> {
        let open = self.calls.open_calls();
        open.filter(|call| &call.branch == branch).collect()
    }

    pub fn call(&self, id: &CallId) -> Option<&Call> {
        self.calls.get(id)
    }

    /// How a call closed, or `None` while it is open.
    pub fn outcome(&self, id: &CallId) -> Option<Outcome> {
        self.calls.outcome(id)
    }

    /// The facts from `since` up to `until`. A branch's facts are its nodes
    /// and moves, and the calls that work on it or that it made.
    pub fn log(
        &self,
        since: Position,
        until: Option<Position>,
        branch: Option<&BranchName>,
    ) -> impl Iterator<Item = (Position, &Fact)> {
        let until = until.unwrap_or(self.log.len()).min(self.log.len());
        let since = since.min(until);
        (since..until)
            .zip(&self.log[since..until])
            .filter(move |(_, fact)| branch.is_none_or(|branch| self.concerns(&fact.event, branch)))
    }

    /// The actor as it was before the fact at `position`.
    pub fn at(&self, position: Position) -> Actor {
        let position = position.min(self.log.len());
        Actor::replay(self.config.clone(), self.log[..position].iter().cloned())
    }

    fn concerns(&self, event: &Event, branch: &BranchName) -> bool {
        let call = match event {
            Event::CallOpened { call } => &call.id,
            Event::CallDispatched { call, .. } | Event::CallClosed { call, .. } => call,
            Event::NodeAppended { branch: on, .. } | Event::BranchMoved { branch: on, .. } => {
                return on == branch;
            }
        };
        self.calls
            .get(call)
            .is_some_and(|call| &call.branch == branch)
            || self.calls.maker(call) == Some(branch)
    }
}
