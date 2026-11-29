mod support;

use std::cell::Cell;
use std::time::{Duration, Instant};

use substructure::{
    Action, Actor, Branch, BranchName, Commit, Event, Fenced, MemoryStore, NewCall, Node, NodeId,
    Outcome, Position, Store,
};
use support::{append, call, create};

/// A memory store that counts the branches it loads.
#[derive(Default)]
struct Counting {
    store: MemoryStore,
    loads: Cell<usize>,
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

fn act<S: Store>(actor: &mut Actor<S>, branch: &str, action: Action) -> Vec<Event>
where
    S::Error: std::fmt::Debug,
{
    let command = substructure::Command::Act(action);
    actor
        .apply(Default::default(), &branch.into(), command)
        .unwrap()
}

fn decide<S: Store>(actor: &mut Actor<S>, branch: &str, actions: Vec<Action>)
where
    S::Error: std::fmt::Debug,
{
    let deciding = actor.branch(&branch.into()).unwrap().unwrap().deciding;
    let call = deciding.expect("an open decision").id;
    let command = substructure::Command::Decide { call, actions };
    actor
        .apply(Default::default(), &branch.into(), command)
        .unwrap();
}

#[test]
fn a_command_loads_only_the_branches_it_touches() {
    let mut actor = Actor::open(Counting::default()).unwrap();
    for n in 0..1000 {
        let branch = format!("idle{n}");
        act(&mut actor, &branch, Action::Move(create(&branch, None)));
    }
    actor.store().loads.set(0);

    let events = act(
        &mut actor,
        "idle500",
        Action::Send(call("turn", "branch", "idle500")),
    );

    assert_eq!(events.len(), 2);
    assert_eq!(actor.store().loads.get(), 1);
}

#[test]
fn a_long_session_stays_fast() {
    let mut actor = Actor::open(MemoryStore::default()).unwrap();
    act(&mut actor, "main", Action::Move(create("main", None)));
    let started = Instant::now();
    let mut tenths = Vec::new();

    for turn in 0..10_000 {
        if turn % 1000 == 0 {
            tenths.push(Instant::now());
        }
        let [question, model, answer] =
            ["question", "model", "answer"].map(|id| format!("{id}{turn}"));
        act(
            &mut actor,
            "main",
            Action::Send(call(&format!("turn{turn}"), "branch", "main")),
        );
        let model_call = NewCall {
            from: Some(question.as_str().into()),
            ..call(&model, "model", "main")
        };
        decide(
            &mut actor,
            "main",
            vec![append(&question), Action::Call(model_call)],
        );
        let close = substructure::Close::new(model.as_str().into(), Outcome::Ok);
        act(&mut actor, "main", Action::Close(close));
        decide(&mut actor, "main", vec![append(&answer)]);
    }
    tenths.push(Instant::now());

    let elapsed = started.elapsed();
    let first = tenths[1] - tenths[0];
    let last = tenths[10] - tenths[9];
    assert!(actor.head() > 100_000, "{}", actor.head());
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    assert!(
        last < first * 3,
        "the last tenth took {last:?}, the first {first:?}"
    );
}
