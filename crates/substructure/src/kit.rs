use std::collections::HashSet;
use std::fmt::Debug;

use serde_json::Value;

use crate::{
    Action, Actor, BranchName, CallId, Close, Command, Commit, Event, Fork, Id, MemoryStore,
    NewCall, NodeId, Outcome, Store, Time,
};

const BRANCHES: [&str; 3] = ["main", "fork", "missing"];

/// Checks that a store does what an actor relies on: commits read back,
/// a branch reads the events that concern it, paths run root first, a commit at the wrong head changes nothing, and events replayed
/// into an empty store give the same branches and nodes. `empty` makes an
/// empty store. Panics on the first failure.
pub fn check_store<S: Store>(empty: impl Fn() -> S)
where
    S::Error: Debug,
{
    let expected = session(MemoryStore::default()).into_store();
    let mut store = session(empty()).into_store();
    reads_match(&store, &expected);
    let path = store.path(&"done".into()).unwrap();
    let path: Vec<NodeId> = path.into_iter().map(|node| node.id).collect();
    assert_eq!(path, ["question", "plan", "done"].map(NodeId::from));

    let head = expected.head().unwrap();
    let all = expected.events(0, head, None).unwrap();
    for at in [head - 1, head + 1] {
        let commit = Commit {
            at,
            events: all[..1].to_vec(),
            branches: Vec::new(),
            nodes: Vec::new(),
        };
        assert!(store.commit(&commit).is_err(), "a commit at {at} went in");
    }
    reads_match(&store, &expected);

    let mut replayed = Actor::open(empty()).unwrap();
    replayed.replay(all).unwrap();
    reads_match(replayed.store(), &expected);
}

/// main serves a turn that forks a subagent, which calls a tool.
fn session<S: Store>(store: S) -> Actor<S>
where
    S::Error: Debug,
{
    let call = |id: &str, kind: &str, branch: &str| NewCall {
        id: id.into(),
        kind: kind.into(),
        branch: branch.into(),
        from: None,
        trace: None,
        body: Value::Null,
        deadline: None,
    };
    let append = |node: &str| Action::Append {
        node: node.into(),
        body: node.into(),
    };
    let create = |branch: &str, tip: Option<&str>| {
        Action::Fork(Fork {
            branch: branch.into(),
            tip: tip.map(NodeId::from),
            worker: "default".into(),
        })
    };
    let mut actor = Actor::open(store).unwrap();
    act(&mut actor, "main", create("main", None));
    act(
        &mut actor,
        "main",
        Action::Send(call("turn", "branch", "main")),
    );
    decide(
        &mut actor,
        "main",
        vec![
            append("question"),
            create("fork", Some("question")),
            append("plan"),
            Action::Call(call("subagent", "branch", "fork")),
        ],
    );
    decide(
        &mut actor,
        "fork",
        vec![append("search"), Action::Call(call("grep", "tool", "fork"))],
    );
    act(
        &mut actor,
        "fork",
        Action::Close(Close::new("grep".into(), Outcome::Ok)),
    );
    let done = |call: &str| Action::Close(Close::new(call.into(), Outcome::Ok));
    decide(&mut actor, "fork", vec![done("subagent")]);
    decide(&mut actor, "main", vec![append("done"), done("turn")]);
    actor
}

fn act<S: Store>(actor: &mut Actor<S>, branch: &str, action: Action)
where
    S::Error: Debug,
{
    actor
        .apply(Time(1), &branch.into(), Command::Act(action))
        .unwrap();
}

fn decide<S: Store>(actor: &mut Actor<S>, branch: &str, actions: Vec<Action>)
where
    S::Error: Debug,
{
    let deciding = actor
        .store()
        .branch(&branch.into())
        .unwrap()
        .unwrap()
        .deciding;
    let call: CallId = deciding.expect("an open decision").id;
    let decide = Command::Decide { call, actions };
    actor.apply(Time(1), &branch.into(), decide).unwrap();
}

/// A branch's events are checked against the memory store, which reads
/// exactly those that concern it.
fn reads_match<S: Store>(actual: &S, expected: &MemoryStore)
where
    S::Error: Debug,
{
    let head = expected.head().unwrap();
    assert_eq!(actual.head().unwrap(), head);
    let events = |since, until, branch: Option<&BranchName>| {
        let read: Vec<Event> = actual.events(since, until, branch).unwrap();
        assert_eq!(read, expected.events(since, until, branch).unwrap());
    };
    events(0, head, None);
    events(2, 5, None);
    for name in BRANCHES.map(BranchName::from) {
        let branch = actual.branch(&name).unwrap();
        assert_eq!(branch, expected.branch(&name).unwrap(), "{name}");
        if let Some(tip) = branch.and_then(|branch| branch.tip) {
            let path = actual.path(&tip).unwrap();
            assert_eq!(path, expected.path(&tip).unwrap(), "{name}");
        }
        events(0, head, Some(&name));
    }
    let ids = ["question", "grep", "unknown"].map(Id::from);
    let existing: HashSet<Id> = actual.existing(&ids).unwrap().into_iter().collect();
    assert_eq!(existing, ["question", "grep"].map(Id::from).into());
}
