mod support;

use std::cell::Cell;
use std::time::{Duration, Instant};

use substructure::{
    Action, Actor, Branch, BranchName, Close, Commit, Event, Fenced, MemoryStore, NewCall, Node,
    NodeId, Outcome, Position, Store,
};
use support::{act, append, call, create, decide};

/// A memory store that counts the branches and nodes it reads.
#[derive(Default)]
struct Counting {
    store: MemoryStore,
    loads: Cell<usize>,
    nodes: Cell<usize>,
}

impl Store for Counting {
    type Error = Fenced;

    fn head(&self) -> Result<Position, Fenced> {
        self.store.head()
    }

    fn branch(&self, name: &BranchName) -> Result<Option<Branch>, Fenced> {
        self.loads.set(self.loads.get() + 1);
        self.store.branch(name)
    }

    fn node(&self, id: &NodeId) -> Result<Option<Node>, Fenced> {
        self.nodes.set(self.nodes.get() + 1);
        self.store.node(id)
    }

    fn existing(&self, ids: &[String]) -> Result<Vec<String>, Fenced> {
        self.store.existing(ids)
    }

    fn events(
        &self,
        since: Position,
        until: Position,
        branch: Option<&BranchName>,
    ) -> Result<Vec<Event>, Fenced> {
        self.store.events(since, until, branch)
    }

    fn commit(&mut self, commit: Commit) -> Result<(), Fenced> {
        self.store.commit(commit)
    }
}

#[test]
fn a_command_loads_only_the_branches_it_touches() {
    let mut actor = Actor::open(Counting::default()).unwrap();
    for n in 0..1000 {
        let branch = format!("idle{n}");
        act(&mut actor, &branch, Action::Move(create(&branch, None))).unwrap();
    }
    actor.store().loads.set(0);

    let events = act(
        &mut actor,
        "idle500",
        Action::Send(call("turn", "branch", "idle500")),
    )
    .unwrap();

    assert_eq!(events.len(), 2);
    assert_eq!(actor.store().loads.get(), 1);
}

#[test]
fn a_long_session_costs_the_same_per_command_however_long_it_grows() {
    let mut actor = Actor::open(Counting::default()).unwrap();
    act(&mut actor, "main", Action::Move(create("main", None))).unwrap();
    let started = Instant::now();
    let mut commands = 0;

    for turn in 0..10_000 {
        let [question, model, answer] =
            ["question", "model", "answer"].map(|id| format!("{id}{turn}"));
        let turn = call(&format!("turn{turn}"), "branch", "main");
        act(&mut actor, "main", Action::Send(turn)).unwrap();
        let model_call = NewCall {
            from: Some(question.as_str().into()),
            ..call(&model, "model", "main")
        };
        let asked = vec![append(&question), Action::Call(model_call)];
        decide(&mut actor, "main", asked).unwrap();
        let close = Close::new(model.as_str().into(), Outcome::Ok);
        act(&mut actor, "main", Action::Close(close)).unwrap();
        decide(&mut actor, "main", vec![append(&answer)]).unwrap();
        commands += 4;
    }

    let store = actor.store();
    assert!(actor.head() > 100_000, "{}", actor.head());
    let loads = store.loads.get();
    assert!(
        loads <= 2 * commands,
        "{loads} branch loads, with the helpers' reads"
    );
    assert!(
        store.nodes.get() <= commands,
        "{} node reads",
        store.nodes.get()
    );
    assert!(started.elapsed() < Duration::from_secs(60));
}
