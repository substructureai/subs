use std::collections::HashSet;
use std::fmt::Debug;

use serde_json::Value;

use crate::{
    Action, Actor, BranchName, CallId, Close, Command, Commit, Event, MemoryStore, Move, NewCall,
    NodeId, Outcome, Store, Time,
};

const BRANCHES: [&str; 3] = ["main", "fork", "missing"];

/// Checks that a store does what an actor relies on: commits read back,
/// a branch reads exactly the events that concern it, paths run root
/// first, a commit at the wrong head changes nothing, and events replayed
/// into an empty store give the same branches and nodes. `empty` makes an
/// empty store. Panics on the first failure.
pub fn check_store<S: Store>(empty: impl Fn() -> S)
where
    S::Error: Debug,
{
    let expected = session(MemoryStore::default());
    let live = session(empty());
    reads_match(&live, &expected);

    let path = live.path(&"done".into()).unwrap();
    let path: Vec<NodeId> = path.into_iter().map(|node| node.id).collect();
    assert_eq!(path, ["question", "plan", "done"].map(NodeId::from));
    let all = live.events(0, live.head(), None).unwrap();
    for name in BRANCHES.map(BranchName::from) {
        let concerning = all.iter().filter(|event| event.concerns(&name));
        let read = live.events(0, live.head(), Some(&name)).unwrap();
        assert_eq!(read, concerning.cloned().collect::<Vec<_>>(), "{name}");
    }

    let mut store = live.into_store();
    for at in [expected.head() - 1, expected.head() + 1] {
        let commit = Commit {
            at,
            events: all[..1].to_vec(),
            branches: Vec::new(),
            nodes: Vec::new(),
        };
        assert!(store.commit(commit).is_err(), "a commit at {at} went in");
    }
    reads_match(&Actor::open(store).unwrap(), &expected);

    let mut replayed = Actor::open(empty()).unwrap();
    replayed.replay(all).unwrap();
    reads_match(&replayed, &expected);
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
        Action::Move(Move {
            branch: branch.into(),
            tip: tip.map(NodeId::from),
            worker: Some("default".into()),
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
    decide(&mut actor, "fork", vec![]);
    decide(&mut actor, "main", vec![append("done")]);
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
    let deciding = actor.branch(&branch.into()).unwrap().unwrap().deciding;
    let call: CallId = deciding.expect("an open decision").id;
    let decide = Command::Decide { call, actions };
    actor.apply(Time(1), &branch.into(), decide).unwrap();
}

fn reads_match<S: Store, T: Store>(actual: &Actor<S>, expected: &Actor<T>)
where
    S::Error: Debug,
    T::Error: Debug,
{
    let head = expected.head();
    assert_eq!(actual.head(), head);
    let events = |branch: Option<&BranchName>| {
        let read: Vec<Event> = actual.events(0, head, branch).unwrap();
        (read, expected.events(0, head, branch).unwrap())
    };
    let (all, all_expected) = events(None);
    assert_eq!(all, all_expected);
    assert_eq!(actual.events(2, 5, None).unwrap(), all_expected[2..5]);
    for name in BRANCHES.map(BranchName::from) {
        let branch = actual.branch(&name).unwrap();
        assert_eq!(branch, expected.branch(&name).unwrap(), "{name}");
        if let Some(tip) = branch.and_then(|branch| branch.tip) {
            assert_eq!(
                actual.path(&tip).unwrap(),
                expected.path(&tip).unwrap(),
                "{name}"
            );
        }
        let (read, read_expected) = events(Some(&name));
        assert_eq!(read, read_expected, "{name}");
    }
    let ids = ["question", "grep", "unknown"].map(String::from);
    let existing = actual.store().existing(&ids).unwrap();
    let existing: HashSet<String> = existing.into_iter().collect();
    assert_eq!(existing, ["question", "grep"].map(String::from).into());
}
