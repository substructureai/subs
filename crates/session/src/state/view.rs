use super::*;
use std::collections::{HashMap, HashSet};

/// A session's state beside its tree. The tree is not serialized: a load
/// replays the state, then reads the tree from the store.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct View {
    pub state: SessionState,
    #[serde(skip)]
    pub tree: crate::tree::Tree,
}

impl View {
    pub fn new(session_id: String) -> Self {
        Self {
            state: SessionState::new(session_id),
            tree: Default::default(),
        }
    }

    pub fn apply(&mut self, event: &EventPayload, ctx: &ApplyContext) {
        let indexed = self.state.apply(event, ctx);
        self.tree.push(&indexed);
    }

    pub fn turn_completed(&self, turn_id: &str) -> bool {
        self.tree.turn_finished(turn_id)
    }

    /// Whether a tool or subagent call has gone out: it is live, or answered.
    pub fn dispatched(&self, id: &str) -> bool {
        let sent = |kind: EffectKind| kind == EffectKind::ToolCall || kind == EffectKind::Subagent;
        self.state
            .effects
            .contains_key(&(EffectKind::ToolCall, id.to_string()))
            || self
                .state
                .effects
                .contains_key(&(EffectKind::Subagent, id.to_string()))
            || self
                .tree
                .answers(id)
                .iter()
                .any(|n| n.fact.answer().is_some_and(|(kind, _)| sent(kind)))
    }

    /// The newest answer to `call` as `kind`, from the log.
    pub fn answer(&self, kind: EffectKind, call: &str) -> Option<crate::tree::NodeRef> {
        self.tree
            .answers(call)
            .into_iter()
            .rev()
            .find(|n| n.fact.answer() == Some((kind, call)))
    }

    /// The question `call` was asked as `kind`: its live asking's, or the one
    /// above its newest answer once it has left the table.
    pub fn question(&self, kind: EffectKind, call: &str) -> Option<crate::tree::NodeRef> {
        if let Some(live) = self.state.effect(kind, call) {
            return live.question.clone();
        }
        let answer = self.answer(kind, call)?;
        self.tree
            .up(answer.parent())
            .find(|n| n.fact.question() == Some((kind, call)))
    }

    /// A settle of work already answered: refused as its live settle would
    /// be, then dropped for the engine and for idempotent kinds, and not
    /// pending for anyone else.
    pub fn settled_late(
        &self,
        kind: EffectKind,
        id: &str,
        caller: &crate::Caller,
    ) -> Result<(), crate::command::SessionError> {
        match kind {
            EffectKind::ToolCall => {
                let asked = self.question(kind, id);
                if let Some(crate::events::EventPayload::ToolCallRequested(tc)) =
                    asked.as_ref().and_then(|n| n.fact.by())
                {
                    self.check_tool_call_caller(tc, caller)?;
                }
            }
            EffectKind::LlmCall => {
                if let crate::Caller::Operator { .. } | crate::Caller::Frontend { .. } = caller {
                    return Err(crate::command::SessionError::EffectWrongHandler);
                }
            }
            EffectKind::Interrupt | EffectKind::Decision => {
                return kind.spec().authorize(self, id, caller);
            }
            _ => kind.spec().authorize(self, id, caller)?,
        }
        match caller {
            crate::Caller::System { .. } => Ok(()),
            _ => Err(crate::command::SessionError::EffectNotPending),
        }
    }

    /// What a tool call's newest answer said, and whether it was an error.
    pub fn tool_result(&self, id: &str) -> Option<(String, bool)> {
        super::effects::tool_result(self.answer(EffectKind::ToolCall, id)?.fact.by()?)
    }

    /// What spawned subagent `call`: its live request, or the question it
    /// was asked as once it has left the table.
    pub fn spawned(&self, call: &str) -> Option<SubagentRequested> {
        if let Some(live) = self.state.subagent(call) {
            return Some(live.clone());
        }
        match self.question(EffectKind::Subagent, call)?.fact.by()? {
            EventPayload::SubagentRequested(p) => Some(p.clone()),
            _ => None,
        }
    }

    /// How `call` last ended as `kind`, once it has left the table.
    pub fn ended(&self, kind: EffectKind, call: &str) -> Option<crate::tree::Outcome> {
        self.answer(kind, call)?.fact.outcome()
    }

    /// Where `branch` points: its leaf while open, else the leaf stored
    /// for it.
    pub fn pointer(&self, branch: &BranchId) -> Option<String> {
        match self.state.branches.contains_key(branch) {
            true => self.state.leaf(branch).map(str::to_string),
            false => self.tree.stored(branch).and_then(|s| s.leaf),
        }
    }

    pub fn at<'a, 'n>(&'a self, node: Option<&'n str>) -> At<'a, 'n> {
        At::new(self, node)
    }

    /// The questions `branch` asked on its path that nothing answers: the
    /// work it owes. A call is one piece of work: any answer to it written
    /// after a question closes that question, on this path or another, and
    /// a call asked again is owed once, at its newest question.
    pub fn open(&self, branch: &BranchId) -> Vec<Asked> {
        let mut answered: HashMap<(EffectKind, String), usize> = HashMap::new();
        let mut open = Vec::new();
        let mut seen: HashSet<(EffectKind, String)> = HashSet::new();
        for node in self.tree.up(self.pointer(branch).as_deref()) {
            if let Some((work, call)) = node.fact.answer() {
                *answered.entry((work, call.to_string())).or_default() += 1;
                continue;
            }
            let Some((work, call)) = node.fact.question() else {
                continue;
            };
            let key = (work, call.to_string());
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(n) = answered.get_mut(&key).filter(|n| **n > 0) {
                *n -= 1;
                continue;
            }
            let elsewhere = self
                .tree
                .answers(call)
                .iter()
                .filter(|a| a.fact.answer() == Some((work, call)))
                .any(|a| a.seq > node.seq);
            if !elsewhere && BranchId::from(node.branch()) == *branch {
                open.push(Asked {
                    work,
                    call: key.1,
                    question: node.id().to_string(),
                });
            }
        }
        open
    }
}

/// A question in the tree that nothing has answered.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Asked {
    pub work: EffectKind,
    pub call: String,
    pub question: String,
}

impl View {
    #[cfg(test)]
    pub fn seed(&mut self, node: crate::tree::Node) {
        let seq = self.tree.unwritten().count() as u64;
        self.state.grow(&node);
        self.tree.seed(Logged { seq, entry: node });
    }

    #[cfg(test)]
    pub fn seed_config(&mut self, config: AgentConfig) {
        let parent = self.leaf(&BranchId::MAIN).map(str::to_string);
        let id = format!("seed-config-{}", self.tree.unwritten().count());
        self.seed(crate::tree::Node {
            place: crate::tree::Place {
                id,
                parent_id: parent,
                branch: None,
                aside: false,
                turn: None,
            },
            fact: crate::tree::Fact::Config { config },
        });
    }

    #[cfg(test)]
    pub fn seed_message(&mut self, message: crate::protocol::NewMessage) {
        self.seed(crate::tree::Node::of_message(&message));
    }
}

impl std::ops::Deref for View {
    type Target = SessionState;
    fn deref(&self) -> &SessionState {
        &self.state
    }
}

impl std::ops::DerefMut for View {
    fn deref_mut(&mut self) -> &mut SessionState {
        &mut self.state
    }
}
