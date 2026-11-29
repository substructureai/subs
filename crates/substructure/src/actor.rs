use std::collections::BTreeSet;

use crate::state::State;
use crate::{
    Branch, BranchName, Call, CallId, Command, Fact, Node, NodeId, Outcome, Position, Refused, Time,
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    /// Kinds refused while a call made from their path has no answer on it.
    pub guarded: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Actor {
    state: State,
}

impl Actor {
    pub fn new(config: Config) -> Self {
        Self {
            state: State::new(config),
        }
    }

    pub fn replay(config: Config, log: impl IntoIterator<Item = Fact>) -> Self {
        Self {
            state: State::replay(config, log),
        }
    }

    /// Checks `command` against the state and returns the facts it wrote.
    /// A refused command writes nothing.
    pub fn apply(&mut self, at: Time, command: Command) -> Result<&[Fact], Refused> {
        self.state.apply(at, command)
    }

    pub fn path(&self, node: &NodeId) -> Vec<&Node> {
        self.state.history.path(Some(node))
    }

    pub fn branch(&self, name: &BranchName) -> Option<&Branch> {
        self.state.branches.get(name).map(|lane| &lane.branch)
    }

    pub fn branches(&self) -> impl Iterator<Item = (&BranchName, &Branch)> {
        let lanes = self.state.branches.iter();
        lanes.map(|(name, lane)| (name, &lane.branch))
    }

    /// Every open call, oldest first.
    pub fn open_calls(&self) -> impl Iterator<Item = &Call> {
        self.state.calls.open_calls()
    }

    /// The calls open on `branch`, oldest first.
    pub fn open(&self, branch: &BranchName) -> Vec<&Call> {
        let open = self.state.calls.open_calls();
        open.filter(|call| &call.branch == branch).collect()
    }

    pub fn call(&self, id: &CallId) -> Option<&Call> {
        self.state.calls.get(id)
    }

    /// How a call closed, or `None` while it is open.
    pub fn outcome(&self, id: &CallId) -> Option<Outcome> {
        self.state.calls.outcome(id)
    }

    /// Unanswered calls: the oldest call made from a node on the path to
    /// `node` that has no answer on that path. Guarded kinds need none.
    pub fn unanswered(&self, node: &NodeId) -> Option<&CallId> {
        self.state.unanswered(node)
    }

    /// The facts from `since` up to `until`. A branch's facts are its nodes
    /// and moves, and the calls that work on it or that it made.
    pub fn log(
        &self,
        since: Position,
        until: Option<Position>,
        branch: Option<&BranchName>,
    ) -> impl Iterator<Item = (Position, &Fact)> {
        let log = &self.state.log;
        let until = until.unwrap_or(log.len()).min(log.len());
        let since = since.min(until);
        (since..until)
            .zip(&log[since..until])
            .filter(move |(_, fact)| {
                branch.is_none_or(|branch| self.state.concerns(&fact.event, branch))
            })
    }

    /// The actor as it was before the fact at `position`.
    pub fn at(&self, position: Position) -> Actor {
        let log = &self.state.log;
        let position = position.min(log.len());
        Actor::replay(self.state.config.clone(), log[..position].iter().cloned())
    }
}
