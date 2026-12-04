mod support;

use std::cell::Cell;
use std::time::{Duration, Instant};

use substructure::{
    Action, Actor, Branch, BranchName, Close, Commit, Event, Fenced, Id, MemoryStore, NewCall,
    Node, NodeId, Outcome, Position, Store,
};
use support::{act, append, call, decide, fork, reset};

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

    fn existing(&self, ids: &[Id]) -> Result<Vec<Id>, Fenced> {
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

    fn commit(&mut self, commit: &Commit) -> Result<(), Fenced> {
        self.store.commit(commit)
    }
}

#[test]
fn a_command_loads_only_the_branches_it_touches() {
    let mut actor = Actor::open(Counting::default()).unwrap();
    for n in 0..1000 {
        let branch = format!("idle{n}");
        act(&mut actor, &branch, fork(&branch, None)).unwrap();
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
fn a_reset_reads_back_only_as_far_as_the_calls_it_made() {
    let mut actor = Actor::open(Counting::default()).unwrap();
    act(&mut actor, "main", fork("main", None)).unwrap();
    act(
        &mut actor,
        "main",
        Action::Send(call("turn", "branch", "main")),
    )
    .unwrap();
    let mut long: Vec<Action> = (0..5000).map(|n| append(&format!("n{n}"))).collect();
    let made_from = |id: &str, node: &str| {
        Action::Call(NewCall {
            from: Some(node.into()),
            ..call(id, "tool", "main")
        })
    };
    long.extend([made_from("near", "n4999"), made_from("nearer", "n4998")]);
    decide(&mut actor, "main", long).unwrap();
    let rewind = |tip: &str| reset("main", Some(&tip.into()));
    let reads = |actor: &Actor<Counting>| actor.store().nodes.replace(0);
    reads(&actor);

    let stay = act(&mut actor, "main", rewind("n4999")).unwrap();
    let stay_reads = reads(&actor);
    let back = act(&mut actor, "main", rewind("n4998")).unwrap();
    let back_reads = reads(&actor);

    assert!(support::closed(&stay).is_empty());
    assert_eq!(
        support::closed(&back),
        vec![("near".into(), Outcome::Cancelled)]
    );
    assert!(
        stay_reads < 10 && back_reads < 10,
        "{stay_reads} and {back_reads} node reads"
    );
}

#[test]
fn a_long_session_costs_the_same_per_command_and_replays_to_the_same_store() {
    let mut actor = Actor::open(Counting::default()).unwrap();
    act(&mut actor, "main", fork("main", None)).unwrap();
    let started = Instant::now();
    let mut commands = 0;

    for turn in 0..10_000 {
        let [question, model, answer] =
            ["question", "model", "answer"].map(|id| format!("{id}{turn}"));
        let turn = format!("turn{turn}");
        act(
            &mut actor,
            "main",
            Action::Send(call(&turn, "branch", "main")),
        )
        .unwrap();
        let model_call = NewCall {
            from: Some(question.as_str().into()),
            ..call(&model, "model", "main")
        };
        let asked = vec![append(&question), Action::Call(model_call)];
        decide(&mut actor, "main", asked).unwrap();
        let close = Close::new(model.as_str().into(), Outcome::Ok);
        act(&mut actor, "main", Action::Close(close)).unwrap();
        let done = Close::new(turn.as_str().into(), Outcome::Ok);
        let answered = vec![append(&answer), Action::Close(done)];
        decide(&mut actor, "main", answered).unwrap();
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
    let mut replayed = Actor::open(MemoryStore::default()).unwrap();
    replayed.replay(support::events(&actor)).unwrap();
    assert!(
        replayed.store() == &store.store,
        "replay leaves the store the commands did"
    );
    assert!(started.elapsed() < Duration::from_secs(60));
}
