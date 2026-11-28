use std::collections::BTreeMap;

use crate::history::History;
use crate::{Branch, BranchName, Event, Fact};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Actor {
    pub(crate) log: Vec<Fact>,
    pub(crate) history: History,
    pub(crate) branches: BTreeMap<BranchName, Branch>,
}

impl Actor {
    pub fn replay(log: impl IntoIterator<Item = Fact>) -> Self {
        let mut actor = Self::default();
        for fact in log {
            actor.fold(&fact.event);
            actor.log.push(fact);
        }
        actor
    }

    fn fold(&mut self, event: &Event) {
        match event {
            Event::NodeAppended { node, branch, .. } => {
                self.history.insert(node.clone());
                self.branch_mut(branch).tip = Some(node.id.clone());
            }
            Event::BranchMoved {
                branch,
                tip,
                worker,
                ..
            } => {
                let moved = self.branches.entry(branch.clone()).or_default();
                moved.tip = tip.clone();
                if let Some(worker) = worker {
                    moved.worker = worker.clone();
                }
            }
        }
    }

    fn branch_mut(&mut self, name: &BranchName) -> &mut Branch {
        self.branches
            .get_mut(name)
            .expect("facts name branches that exist")
    }
}
