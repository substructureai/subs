use crate::state::State;
use crate::{Branch, BranchName, Command, Fact, Node, NodeId, Position, Refused, Time};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Actor {
    state: State,
}

impl Actor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn replay(log: impl IntoIterator<Item = Fact>) -> Self {
        Self {
            state: State::replay(log),
        }
    }

    /// Checks `command`, addressed to `branch`, and returns the facts it
    /// wrote. A refused command writes nothing.
    pub fn apply(
        &mut self,
        at: Time,
        branch: &BranchName,
        command: Command,
    ) -> Result<&[Fact], Refused> {
        self.state.apply(at, branch, command)
    }

    pub fn path(&self, node: &NodeId) -> Vec<&Node> {
        self.state.history.path(Some(node))
    }

    pub fn branch(&self, name: &BranchName) -> Option<&Branch> {
        self.state.branch(name)
    }

    /// The facts from `since` up to `until`, or those that concern `branch`.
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
            .filter(move |(_, fact)| branch.is_none_or(|branch| fact.event.concerns(branch)))
    }

    /// The actor as it was before the fact at `position`.
    pub fn at(&self, position: Position) -> Actor {
        let log = &self.state.log;
        let position = position.min(log.len());
        Actor::replay(log[..position].iter().cloned())
    }
}
