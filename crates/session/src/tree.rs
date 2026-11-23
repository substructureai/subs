use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::events::{BranchStarted, EventPayload};
use crate::protocol::{
    AgentConfig, DraftMessage, EffectKind, LlmTool, Message, NewMessage, WorkerState,
};
use crate::state::{BranchId, Logged};
use crate::store::StoreError;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Hung off a path no pointer is on, so it moves no leaf.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub aside: bool,
    /// The turn it was written in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
}

/// How a piece of work ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Failed,
    Cancelled,
    /// Its pointer moved off it, or its branch closed.
    Left,
    /// A detached run started; its result comes later.
    Acknowledged,
}

impl Outcome {
    fn withdrawn(reason: crate::events::Withdrawn) -> Self {
        match reason {
            crate::events::Withdrawn::Left => Outcome::Left,
            crate::events::Withdrawn::Cancelled => Outcome::Cancelled,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fact {
    Message {
        message: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        copied_from: Option<String>,
    },
    State {
        state: WorkerState,
    },
    Config {
        config: AgentConfig,
    },
    Reset {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<AgentConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },
    Context {
        call: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        placed: Vec<crate::prompt_context::Placed>,
        tools: Tools,
        asked: Asked,
    },
    /// Work asked of a tool, a person or the engine, with the event that
    /// asked it. A model call's question is its context node.
    Ask {
        work: EffectKind,
        call: String,
        by: Box<EventPayload>,
    },
    /// The answer to a question above it, with the event that answered it.
    Answer {
        work: EffectKind,
        call: String,
        by: Box<EventPayload>,
    },
}

impl Fact {
    /// The work this fact asks for.
    pub fn question(&self) -> Option<(EffectKind, &str)> {
        match self {
            Fact::Ask { work, call, .. } => Some((*work, call)),
            Fact::Context { call, .. } => Some((EffectKind::LlmCall, call)),
            _ => None,
        }
    }

    /// The event that asked or answered, for a question or an answer.
    pub fn by(&self) -> Option<&EventPayload> {
        match self {
            Fact::Ask { by, .. } | Fact::Answer { by, .. } => Some(by),
            _ => None,
        }
    }

    /// How the work this fact answers ended.
    pub fn outcome(&self) -> Option<Outcome> {
        let Fact::Answer { by, .. } = self else {
            return None;
        };
        Some(match &**by {
            EventPayload::SubagentStarted(_) => Outcome::Acknowledged,
            EventPayload::SubagentTurnCompleted(p) if p.error.is_some() => Outcome::Failed,
            EventPayload::ToolCallErrored(_)
            | EventPayload::LlmCallErrored(_)
            | EventPayload::SubagentErrored(_)
            | EventPayload::System1CallErrored(_)
            | EventPayload::ConnectorSyncErrored(_)
            | EventPayload::DecisionErrored(_) => Outcome::Failed,
            EventPayload::CallVoided(p) => Outcome::withdrawn(p.reason),
            EventPayload::DecisionDropped(p) => Outcome::withdrawn(p.reason),
            EventPayload::InterruptResumed(p) => {
                let status = serde_json::from_value::<crate::protocol::InterruptResolution>(
                    p.payload.clone(),
                )
                .map(|r| r.status);
                match status {
                    Ok(crate::protocol::ResumeStatus::Cancelled) => Outcome::Cancelled,
                    _ => Outcome::Done,
                }
            }
            _ => Outcome::Done,
        })
    }

    /// The work this fact answers.
    pub fn answer(&self) -> Option<(EffectKind, &str)> {
        match self {
            Fact::Answer { work, call, .. } => Some((*work, call)),
            _ => None,
        }
    }

    /// The tools a context node records its call was sent.
    pub fn tools(&self) -> Option<&Tools> {
        match self {
            Fact::Context { tools, .. } => Some(tools),
            _ => None,
        }
    }

    /// The tools a context node records its call asked for.
    pub fn asked_tools(&self) -> Option<&Tools> {
        match self {
            Fact::Context { asked, .. } => Some(&asked.tools),
            _ => None,
        }
    }
}

/// What a call asked for. Its tools are recorded as the tools it was sent
/// are.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asked {
    pub llm: String,
    pub model: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::json::option_f64"
    )]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<crate::protocol::ReasoningConfig>,
    pub stream: bool,
    pub retry: crate::protocol::RetryPolicy,
    pub tools: Tools,
}

/// The tools a call was sent. `As` names the context node that holds the
/// same set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tools {
    Set(Option<Vec<LlmTool>>),
    As(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    #[serde(flatten)]
    pub place: Place,
    #[serde(flatten)]
    pub fact: Fact,
}

impl Node {
    pub fn id(&self) -> &str {
        &self.place.id
    }

    pub fn parent(&self) -> Option<&str> {
        self.place.parent_id.as_deref()
    }

    pub fn branch(&self) -> Option<&str> {
        self.place.branch.as_deref()
    }

    pub fn message(&self) -> Option<&Message> {
        match &self.fact {
            Fact::Message { message, .. } => Some(message),
            _ => None,
        }
    }

    /// The call this node answers: a tool result's call, or an answer's.
    pub fn answers(&self) -> Option<&str> {
        match &self.fact {
            Fact::Message { message, .. } if message.role == crate::protocol::Role::Tool => {
                message.tool_call_id.as_deref()
            }
            Fact::Answer { call, .. } => Some(call),
            _ => None,
        }
    }

    pub fn of_message(m: &NewMessage) -> Self {
        Node {
            place: Place {
                id: m.message.id.clone(),
                parent_id: m.parent_id.clone(),
                branch: m.branch.clone(),
                aside: false,
                turn: m.turn.clone(),
            },
            fact: Fact::Message {
                message: m.message.clone(),
                copied_from: m.copied_from.clone(),
            },
        }
    }
}

pub type NodeRef = Arc<Logged<Node>>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stored {
    pub leaf: Option<String>,
    pub from: Option<String>,
    /// The name it started with: for a subagent's branch, the subagent's.
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Pending {
    started: Option<Stored>,
    leaf: Option<String>,
}

pub trait Nodes: Send + Sync {
    fn node(&self, id: &str) -> Result<Option<NodeRef>, StoreError>;
    fn ancestors(&self, id: &str, limit: usize) -> Result<Vec<NodeRef>, StoreError>;
    fn children(&self, parent: &str, branch: Option<&str>) -> Result<Vec<NodeRef>, StoreError>;
    fn answers(&self, call: &str) -> Result<Vec<NodeRef>, StoreError>;
    fn stored(&self, branch: &BranchId) -> Result<Option<Stored>, StoreError>;
    fn versions(
        &self,
        prev: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<NodeRef>, StoreError>;
    fn turn_finished(&self, id: &str) -> Result<bool, StoreError>;
    fn cache(&self, _nodes: Vec<NodeRef>) {}
}

#[derive(Default)]
pub struct Tree {
    source: Option<Arc<dyn Nodes>>,
    unwritten: HashMap<String, NodeRef>,
    pending: HashMap<BranchId, Pending>,
    turns: HashSet<String>,
    poisoned: Mutex<Option<StoreError>>,
}

impl Clone for Tree {
    fn clone(&self) -> Self {
        Tree {
            source: self.source.clone(),
            unwritten: self.unwritten.clone(),
            pending: self.pending.clone(),
            turns: self.turns.clone(),
            poisoned: Mutex::default(),
        }
    }
}

impl std::fmt::Debug for Tree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tree")
            .field("stored", &self.source.is_some())
            .field("unwritten", &self.unwritten.len())
            .finish()
    }
}

impl Tree {
    pub fn over(source: Arc<dyn Nodes>) -> Self {
        Tree {
            source: Some(source),
            ..Tree::default()
        }
    }

    pub(crate) fn poisoned(&self) -> Option<StoreError> {
        self.poisoned.lock().ok()?.take()
    }

    fn read<T: Default>(&self, read: impl FnOnce(&dyn Nodes) -> Result<T, StoreError>) -> T {
        let Some(source) = &self.source else {
            return T::default();
        };
        read(source.as_ref()).unwrap_or_else(|error| {
            if let Ok(mut poisoned) = self.poisoned.lock() {
                poisoned.get_or_insert(error);
            }
            T::default()
        })
    }

    pub fn tools(&self, id: &str) -> Option<Vec<LlmTool>> {
        self.resolve(id, Fact::tools)
    }

    pub fn resolve(&self, id: &str, pick: fn(&Fact) -> Option<&Tools>) -> Option<Vec<LlmTool>> {
        let node = self.get(id)?;
        match pick(&node.fact)? {
            Tools::As(set) => self.resolve(set, pick),
            Tools::Set(tools) => tools.clone(),
        }
    }

    pub fn get(&self, id: &str) -> Option<NodeRef> {
        match self.unwritten.get(id) {
            Some(node) => Some(node.clone()),
            None => self.read(|s| s.node(id)),
        }
    }

    pub fn has(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    pub fn turn_finished(&self, id: &str) -> bool {
        self.turns.contains(id) || self.read(|s| s.turn_finished(id))
    }

    pub fn push(&mut self, indexed: &Indexed) {
        if let Some(id) = indexed.turn {
            self.turns.insert(id.to_string());
        }
        if let Some(node) = &indexed.node {
            self.unwritten
                .entry(node.id().to_string())
                .or_insert_with(|| node.clone());
        }
        let key = BranchId::from(indexed.branch());
        if let Some(p) = indexed.started.filter(|_| !indexed.continues()) {
            self.pending.insert(
                key.clone(),
                Pending {
                    started: Some(Stored {
                        leaf: None,
                        from: p.from.clone(),
                        name: p.name.clone(),
                    }),
                    leaf: None,
                },
            );
        }
        if let Some(leaf) = &indexed.leaf {
            self.pending.entry(key).or_default().leaf = Some(leaf.clone());
        }
    }

    pub fn stored(&self, branch: &BranchId) -> Option<Stored> {
        let Some(pending) = self.pending.get(branch) else {
            return self.read(|s| s.stored(branch));
        };
        let mut stored = match &pending.started {
            Some(started) => Some(started.clone()),
            None => self.read(|s| s.stored(branch)),
        };
        if let Some(leaf) = &pending.leaf {
            stored.get_or_insert_with(Stored::default).leaf = Some(leaf.clone());
        }
        stored
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn seed(&mut self, node: Logged<Node>) {
        self.unwritten
            .entry(node.id().to_string())
            .or_insert_with(|| Arc::new(node));
    }

    pub fn written(&mut self) {
        let Some(source) = &self.source else {
            return;
        };
        self.pending.clear();
        self.turns.clear();
        source.cache(self.unwritten.drain().map(|(_, node)| node).collect());
    }

    pub fn unwritten(&self) -> impl Iterator<Item = &NodeRef> {
        self.unwritten.values()
    }

    pub fn up(&self, from: Option<&str>) -> Ancestors<'_> {
        Ancestors {
            tree: self,
            cursor: from.map(str::to_string),
            stored: Vec::new().into_iter(),
            steps: 0,
        }
    }

    pub fn children(&self, parent: &str, branch: Option<&str>) -> Vec<NodeRef> {
        let mut found = self.read(|s| s.children(parent, branch));
        found.extend(
            self.unwritten
                .values()
                .filter(|n| n.parent() == Some(parent) && n.branch() == branch)
                .cloned(),
        );
        found.sort_by_key(|n| n.seq);
        found
    }

    /// The nodes that answer `call`, oldest first.
    pub fn answers(&self, call: &str) -> Vec<NodeRef> {
        let mut found = self.read(|s| s.answers(call));
        found.extend(
            self.unwritten
                .values()
                .filter(|n| n.answers() == Some(call))
                .cloned(),
        );
        found.sort_by_key(|n| n.seq);
        found
    }

    pub fn versions(&self, message: &str) -> Vec<String> {
        let Some(node) = self.get(message).filter(|n| n.message().is_some()) else {
            return Vec::new();
        };
        let prev = self.message_at(node.parent());
        let branch = node.branch().map(str::to_string);
        let mut found = self.read(|s| s.versions(prev.as_deref(), branch.as_deref()));
        found.extend(
            self.unwritten
                .values()
                .filter(|n| n.message().is_some() && n.branch() == branch.as_deref())
                .filter(|n| self.message_at(n.parent()) == prev)
                .cloned(),
        );
        found.sort_by_key(|n| n.seq);
        found.dedup_by(|a, b| a.id() == b.id());
        found.into_iter().map(|n| n.id().to_string()).collect()
    }

    pub fn newest(&self, from: &str) -> String {
        let mut at = from.to_string();
        let branch = self.get(from).and_then(|n| n.branch().map(str::to_string));
        while let Some(next) = self
            .children(&at, branch.as_deref())
            .into_iter()
            .rfind(|n| !n.place.aside)
        {
            at = next.id().to_string();
        }
        at
    }

    pub fn path_ids(&self, leaf: &str) -> HashSet<String> {
        self.up(Some(leaf)).map(|n| n.id().to_string()).collect()
    }

    pub fn messages(&self, leaf: Option<&str>) -> Vec<Message> {
        let mut path: Vec<Message> = self.up(leaf).filter_map(|n| n.message().cloned()).collect();
        path.reverse();
        path
    }

    pub fn message_at(&self, node: Option<&str>) -> Option<String> {
        self.up(node)
            .find(|n| n.message().is_some())
            .map(|n| n.id().to_string())
    }

    pub fn shared(
        &self,
        view: &[DraftMessage],
        matches: impl Fn(&DraftMessage, &Node) -> bool,
    ) -> usize {
        let mut last: Option<String> = None;
        let mut count = 0;
        for draft in view {
            let Some(node) = draft.id.as_deref().and_then(|id| self.get(id)) else {
                break;
            };
            if node.message().is_none()
                || self.message_at(node.parent()) != last
                || !matches(draft, &node)
            {
                break;
            }
            last = Some(node.id().to_string());
            count += 1;
        }
        count
    }

    /// Where a view joins `onto`'s branch: after the messages it shares with
    /// the tree, and the facts that trail them.
    pub fn landing(&self, view: &[DraftMessage], onto: Onto<'_>, regenerate: bool) -> Landing {
        let path = std::cell::OnceCell::new();
        let on_path = |id: &str| {
            path.get_or_init(|| onto.leaf.map(|l| self.path_ids(l)).unwrap_or_default())
                .contains(id)
        };
        let full = self.shared(view, |_, node| {
            BranchId::from(node.branch()) == *onto.branch || on_path(node.id())
        });
        let shared = match regenerate && full == view.len() {
            true => through_last_reply(view),
            false => full,
        };
        let last = |n: usize| n.checked_sub(1).and_then(|i| view[i].id.as_deref());
        let at = match self.fork_on(onto.leaf, last(full), onto.floor) {
            Some(at) if shared == full => at,
            Some(_) => self.fork_on(onto.leaf, last(shared), onto.floor).flatten(),
            None => match last(shared) {
                Some(message) => Some(self.tail(message)),
                None => self.fork_on(onto.leaf, None, onto.floor).flatten(),
            },
        };
        Landing { at, shared }
    }

    /// A message already follows `at` on `branch`.
    pub fn message_follows(&self, at: Option<&str>, leaf: Option<&str>, branch: &BranchId) -> bool {
        match at {
            Some(at) => self
                .children(at, branch.name())
                .iter()
                .any(|n| n.message().is_some()),
            None => self.up(leaf).any(|n| n.message().is_some()),
        }
    }

    fn fork_on(
        &self,
        leaf: Option<&str>,
        message: Option<&str>,
        floor: Option<&str>,
    ) -> Option<Option<String>> {
        let mut fork = leaf.map(str::to_string);
        for node in self.up(leaf) {
            if Some(node.id()) == message || Some(node.id()) == floor {
                return Some(fork);
            }
            if node.message().is_some() {
                fork = node.parent().map(str::to_string);
            }
        }
        message.is_none().then_some(fork)
    }

    fn tail(&self, message: &str) -> String {
        let mut at = message.to_string();
        let branch = self
            .get(message)
            .and_then(|n| n.branch().map(str::to_string));
        loop {
            let children = self.children(&at, branch.as_deref());
            let Some(next) = children
                .iter()
                .rev()
                .find(|n| n.message().is_none() && !n.place.aside)
            else {
                return at;
            };
            at = next.id().to_string();
        }
    }
}

pub struct Onto<'a> {
    pub branch: &'a BranchId,
    pub leaf: Option<&'a str>,
    pub floor: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Landing {
    pub at: Option<String>,
    pub shared: usize,
}

/// How many of `view` run through its last message that is not the user's.
fn through_last_reply(view: &[DraftMessage]) -> usize {
    view.iter()
        .rposition(|m| m.role != crate::protocol::Role::User)
        .map_or(0, |i| i + 1)
}

const ANCESTORS: usize = 256;

pub struct Ancestors<'a> {
    tree: &'a Tree,
    cursor: Option<String>,
    stored: std::vec::IntoIter<NodeRef>,
    steps: usize,
}

impl Iterator for Ancestors<'_> {
    type Item = NodeRef;

    fn next(&mut self) -> Option<NodeRef> {
        if let Some(node) = self.stored.next() {
            return Some(node);
        }
        let id = self.cursor.take()?;
        match self.tree.unwritten.get(&id) {
            Some(node) => {
                self.steps += 1;
                if self.steps <= self.tree.unwritten.len() {
                    self.cursor = node.parent().map(str::to_string);
                }
                Some(node.clone())
            }
            None => {
                let mut chunk = self.tree.read(|s| s.ancestors(&id, ANCESTORS));
                if chunk.len() == ANCESTORS {
                    self.cursor = chunk.pop().map(|n| n.id().to_string());
                }
                self.stored = chunk.into_iter();
                self.stored.next()
            }
        }
    }
}

pub struct Indexed<'a> {
    pub seq: u64,
    pub node: Option<NodeRef>,
    pub started: Option<&'a BranchStarted>,
    moved: Option<&'a str>,
    pub leaf: Option<String>,
    pub turn: Option<&'a str>,
}

impl Indexed<'_> {
    pub fn branch(&self) -> Option<&str> {
        self.moved.or_else(|| self.node.as_ref()?.branch())
    }

    pub fn stored(&self, known: Option<Stored>) -> Option<Stored> {
        let mut stored = match self.started {
            Some(p) if p.leaf.is_none() => Some(Stored {
                leaf: None,
                from: p.from.clone(),
                name: p.name.clone(),
            }),
            _ => known,
        };
        if let Some(leaf) = &self.leaf {
            stored.get_or_insert_with(Stored::default).leaf = Some(leaf.clone());
        }
        stored
    }

    pub fn continues(&self) -> bool {
        self.started.is_some_and(|p| p.leaf.is_some())
    }

    pub fn moves(&self) -> bool {
        self.leaf.is_some() || self.started.is_some()
    }

    pub fn answers(&self) -> Option<&str> {
        self.node.as_ref()?.answers()
    }
}

pub fn index(seq: u64, event: &EventPayload) -> Indexed<'_> {
    let node = Node::of_event(event).map(|entry| Arc::new(Logged { seq, entry }));
    let (started, moved) = match event {
        EventPayload::BranchStarted(p) => (Some(&**p), Some(p.id.as_str())),
        EventPayload::BranchFinished(p) => (None, Some(p.id.as_str())),
        EventPayload::BranchMoved(p) => (None, p.branch.as_deref()),
        _ => (None, None),
    };
    let leaf = match event {
        EventPayload::BranchMoved(p) => Some(p.leaf.clone()),
        EventPayload::BranchStarted(p) if p.leaf.is_some() => p.leaf.clone(),
        _ => node
            .as_ref()
            .filter(|n| !n.place.aside)
            .map(|n| n.id().to_string()),
    };
    Indexed {
        seq,
        node,
        started,
        moved,
        leaf,
        turn: match event {
            EventPayload::TurnCompleted(p) => Some(p.turn_id.as_str()),
            _ => None,
        },
    }
}

fn ask(node: &Option<Place>, work: EffectKind, call: &str, by: &EventPayload) -> Option<Node> {
    Some(Node {
        place: node.clone()?,
        fact: Fact::Ask {
            work,
            call: call.to_string(),
            by: Box::new(by.clone()),
        },
    })
}

fn answer(node: &Option<Place>, work: EffectKind, call: &str, by: &EventPayload) -> Option<Node> {
    Some(Node {
        place: node.clone()?,
        fact: Fact::Answer {
            work,
            call: call.to_string(),
            by: Box::new(by.clone()),
        },
    })
}

/// Where an event puts its node, for an event that writes one.
pub fn place_mut(payload: &mut EventPayload) -> Option<&mut Place> {
    match payload {
        EventPayload::StateUpdated(v) => Some(&mut v.node),
        EventPayload::ConfigUpdated(v) => Some(&mut v.node),
        EventPayload::ConfigReset(v) => Some(&mut v.node),
        EventPayload::ContextPlaced(c) => Some(&mut c.node),
        EventPayload::ToolCallRequested(p) => p.node.as_mut(),
        EventPayload::SubagentRequested(p) => p.node.as_mut(),
        EventPayload::SubagentStarted(p) => p.node.as_mut(),
        EventPayload::SubagentTurnCompleted(p) => p.node.as_mut(),
        EventPayload::SubagentErrored(p) => p.node.as_mut(),
        EventPayload::SessionInterrupted(p) => p.node.as_mut(),
        EventPayload::InterruptResumed(p) => p.node.as_mut(),
        EventPayload::ConnectorSyncRequested(p) => p.node.as_mut(),
        EventPayload::ConnectorSyncCompleted(p) => p.node.as_mut(),
        EventPayload::ConnectorSyncErrored(p) => p.node.as_mut(),
        EventPayload::System1CallRequested(p) => p.node.as_mut(),
        EventPayload::System1CallCompleted(p) => p.node.as_mut(),
        EventPayload::System1CallErrored(p) => p.node.as_mut(),
        EventPayload::DecisionDispatched(p) => p.node.as_mut(),
        EventPayload::DecisionCompleted(p) => p.node.as_mut(),
        EventPayload::DecisionErrored(p) => p.node.as_mut(),
        EventPayload::DecisionDropped(p) => p.node.as_mut(),
        EventPayload::CallVoided(p) => p.node.as_mut(),
        EventPayload::ToolCallCompleted(p) => p.node.as_mut(),
        EventPayload::ToolCallErrored(p) => p.node.as_mut(),
        EventPayload::LlmCallCompleted(p) => p.node.as_mut(),
        EventPayload::LlmCallErrored(p) => p.node.as_mut(),
        _ => None,
    }
}

impl Node {
    pub(crate) fn of_event(payload: &EventPayload) -> Option<Node> {
        Some(match payload {
            EventPayload::NewMessage(m) => Node::of_message(m),
            EventPayload::StateUpdated(v) => Node {
                place: v.node.clone(),
                fact: Fact::State {
                    state: v.state.clone(),
                },
            },
            EventPayload::ConfigUpdated(v) => Node {
                place: v.node.clone(),
                fact: Fact::Config {
                    config: v.config.clone(),
                },
            },
            EventPayload::ConfigReset(v) => Node {
                place: v.node.clone(),
                fact: Fact::Reset {
                    config: v.config.clone(),
                    agent: v.agent.clone(),
                },
            },
            EventPayload::ToolCallRequested(p) => {
                ask(&p.node, EffectKind::ToolCall, &p.id, payload)?
            }
            EventPayload::SubagentRequested(p) => {
                ask(&p.node, EffectKind::Subagent, &p.id, payload)?
            }
            EventPayload::SubagentStarted(p) => {
                answer(&p.node, EffectKind::Subagent, &p.id, payload)?
            }
            EventPayload::SubagentTurnCompleted(p) => {
                answer(&p.node, EffectKind::Subagent, &p.id, payload)?
            }
            EventPayload::SubagentErrored(p) => {
                answer(&p.node, EffectKind::Subagent, &p.id, payload)?
            }
            EventPayload::SessionInterrupted(p) => {
                ask(&p.node, EffectKind::Interrupt, &p.interrupt_id, payload)?
            }
            EventPayload::InterruptResumed(p) => {
                answer(&p.node, EffectKind::Interrupt, &p.interrupt_id, payload)?
            }
            EventPayload::ConnectorSyncRequested(p) => ask(
                &p.node,
                EffectKind::ConnectorSync,
                &p.path.to_string(),
                payload,
            )?,
            EventPayload::ConnectorSyncCompleted(p) => answer(
                &p.node,
                EffectKind::ConnectorSync,
                &p.path.to_string(),
                payload,
            )?,
            EventPayload::ConnectorSyncErrored(p) => answer(
                &p.node,
                EffectKind::ConnectorSync,
                &p.path.to_string(),
                payload,
            )?,
            EventPayload::System1CallRequested(p) => {
                ask(&p.node, EffectKind::System1Call, &p.id, payload)?
            }
            EventPayload::System1CallCompleted(p) => {
                answer(&p.node, EffectKind::System1Call, &p.id, payload)?
            }
            EventPayload::System1CallErrored(p) => {
                answer(&p.node, EffectKind::System1Call, &p.id, payload)?
            }
            EventPayload::DecisionDispatched(p) => {
                ask(&p.node, EffectKind::Decision, &p.id, payload)?
            }
            EventPayload::DecisionCompleted(p) => {
                answer(&p.node, EffectKind::Decision, &p.id, payload)?
            }
            EventPayload::DecisionErrored(p) => {
                answer(&p.node, EffectKind::Decision, &p.id, payload)?
            }
            EventPayload::DecisionDropped(p) => {
                answer(&p.node, EffectKind::Decision, &p.id, payload)?
            }
            EventPayload::CallVoided(p) => answer(&p.node, p.kind, &p.id, payload)?,
            EventPayload::ToolCallCompleted(p) => {
                answer(&p.node, EffectKind::ToolCall, &p.id, payload)?
            }
            EventPayload::ToolCallErrored(p) => {
                answer(&p.node, EffectKind::ToolCall, &p.id, payload)?
            }
            EventPayload::LlmCallCompleted(p) => {
                answer(&p.node, EffectKind::LlmCall, &p.id, payload)?
            }
            EventPayload::LlmCallErrored(p) => {
                answer(&p.node, EffectKind::LlmCall, &p.id, payload)?
            }
            EventPayload::ContextPlaced(c) => Node {
                place: c.node.clone(),
                fact: Fact::Context {
                    call: c.call.clone(),
                    placed: c.placed.clone(),
                    tools: c.tools.clone(),
                    asked: c.asked.clone(),
                },
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(
        tree: &mut Tree,
        seq: u64,
        id: &str,
        parent: Option<&str>,
        work: EffectKind,
        aside: bool,
    ) {
        let place = Place {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            branch: None,
            aside,
            turn: None,
        };
        let fact = Fact::Ask {
            work,
            call: id.to_string(),
            by: Box::new(EventPayload::SessionDone(crate::events::SessionDone {})),
        };
        tree.seed(Logged {
            seq,
            entry: Node { place, fact },
        });
    }

    #[test]
    fn a_held_question_and_answer_survive_a_snapshot() {
        let place = |id: &str| Place {
            id: id.to_string(),
            parent_id: None,
            branch: None,
            aside: false,
            turn: None,
        };
        let asked = Asked {
            llm: "claude".to_string(),
            model: "m".to_string(),
            temperature: Some(0.7),
            max_completion_tokens: Some(512),
            reasoning: None,
            stream: false,
            retry: crate::protocol::RetryPolicy::no_retry(),
            tools: Tools::Set(None),
        };
        let usage = crate::protocol::Usage {
            input: 10,
            output: 5,
            ..Default::default()
        };
        let completed: EventPayload = serde_json::from_value(serde_json::json!({
            "type": "llm.call.completed",
            "id": "c1",
            "attempt": 0,
            "response": {"model": "m", "content": "hi", "usage": usage, "cost": "0.0123"},
        }))
        .unwrap();
        let nodes = [
            Node {
                place: place("q"),
                fact: Fact::Context {
                    call: "c1".to_string(),
                    placed: Vec::new(),
                    tools: Tools::Set(None),
                    asked,
                },
            },
            Node {
                place: place("a"),
                fact: Fact::Answer {
                    work: EffectKind::LlmCall,
                    call: "c1".to_string(),
                    by: Box::new(completed),
                },
            },
        ];
        for (seq, entry) in nodes.into_iter().enumerate() {
            let node: NodeRef = Arc::new(Logged {
                seq: seq as u64,
                entry,
            });
            let json = serde_json::to_string(&node).unwrap();
            let back: NodeRef = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }

    #[test]
    fn a_landing_never_follows_an_aside_node() {
        let mut tree = Tree::default();
        put(&mut tree, 0, "m", None, EffectKind::ToolCall, false);
        put(&mut tree, 1, "q", Some("m"), EffectKind::ToolCall, false);
        put(
            &mut tree,
            2,
            "s",
            Some("q"),
            EffectKind::ConnectorSync,
            true,
        );
        assert_eq!(tree.tail("m"), "q");
        assert_eq!(tree.newest("m"), "q");
    }
}
