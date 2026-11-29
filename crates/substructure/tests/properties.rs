mod support;

use std::collections::{HashMap, HashSet};

use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use serde_json::json;
use substructure::{
    Action, Branch, BranchName, Call, CallId, Close, Command, DECIDE, Error, Event, Move, NewCall,
    NodeId, Outcome, Refused, Store, Time,
};
use support::{Session, create, session};

const BRANCHES: [&str; 4] = ["main", "left", "right", "new"];
const KINDS: [&str; 3] = ["branch", "model", "tool"];
const OUTCOMES: [Outcome; 4] = [
    Outcome::Ok,
    Outcome::Error,
    Outcome::Cancelled,
    Outcome::TimedOut,
];

#[derive(Clone, Debug)]
struct Make {
    kind: usize,
    branch: usize,
    from: Option<usize>,
    deadline: Option<u64>,
    repeat: Option<usize>,
}

#[derive(Clone, Debug)]
enum Act {
    Append,
    Move {
        branch: usize,
        tip: Option<usize>,
        worker: bool,
    },
    Call(Make),
    Send(Make),
    Close {
        call: usize,
        outcome: usize,
    },
}

#[derive(Clone, Debug)]
enum Step {
    Outside { act: Act, address: Option<usize> },
    Dispatched { call: usize },
    Decide { decision: usize, actions: Vec<Act> },
}

fn make() -> impl Strategy<Value = Make> {
    let kind = prop_oneof![2 => Just(0), 1 => Just(1), 2 => Just(2)];
    let from = option::weighted(0.6, 0..8usize);
    let repeat = option::weighted(0.1, 0..8usize);
    (kind, 0..4usize, from, option::of(0..100u64), repeat).prop_map(
        |(kind, branch, from, deadline, repeat)| Make {
            kind,
            branch,
            from,
            deadline,
            repeat,
        },
    )
}

fn moved() -> impl Strategy<Value = Act> {
    (0..4usize, option::of(0..8usize), prop::bool::weighted(0.3)).prop_map(
        |(branch, tip, worker)| Act::Move {
            branch,
            tip,
            worker,
        },
    )
}

fn closed() -> impl Strategy<Value = Act> {
    (0..8usize, 0..4usize).prop_map(|(call, outcome)| Act::Close { call, outcome })
}

fn action() -> impl Strategy<Value = Act> {
    prop_oneof![
        4 => Just(Act::Append),
        1 => moved(),
        4 => make().prop_map(Act::Call),
        1 => make().prop_map(Act::Send),
        3 => closed(),
    ]
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let outside = prop_oneof![
        3 => make().prop_map(|make| Act::Send(Make { from: None, ..make })),
        1 => moved(),
        3 => closed(),
    ];
    let address = option::weighted(0.1, 0..4usize);
    let step = prop_oneof![
        4 => (outside, address).prop_map(|(act, address)| Step::Outside { act, address }),
        1 => (0..8usize).prop_map(|call| Step::Dispatched { call }),
        4 => (0..4usize, vec(action(), 1..5))
            .prop_map(|(decision, actions)| Step::Decide { decision, actions }),
    ];
    vec(step, 1..80)
}

/// What the log says about calls.
struct Calls {
    opened: Vec<Call>,
    closes: HashMap<CallId, usize>,
}

impl Calls {
    fn of(session: &Session) -> Self {
        let mut calls = Calls {
            opened: Vec::new(),
            closes: HashMap::new(),
        };
        for event in support::events(session) {
            match event {
                Event::CallOpened { call, .. } => calls.opened.push(call),
                Event::CallClosed { call, .. } => *calls.closes.entry(call.id).or_default() += 1,
                _ => {}
            }
        }
        calls
    }

    fn get(&self, id: &CallId) -> Option<&Call> {
        self.opened.iter().find(|call| &call.id == id)
    }

    fn is_open(&self, id: &CallId) -> bool {
        self.get(id).is_some() && !self.closes.contains_key(id)
    }

    fn open(&self) -> impl Iterator<Item = &Call> {
        self.opened.iter().filter(|call| self.is_open(&call.id))
    }

    /// The open calls that an open decision serves.
    fn served(&self) -> impl Iterator<Item = &Call> {
        let decisions = self.open().filter(|call| call.kind == DECIDE);
        let served: HashSet<&CallId> = decisions.filter_map(|call| call.parent.as_ref()).collect();
        self.open().filter(move |call| served.contains(&call.id))
    }
}

/// Turns generated steps into commands that name what the session holds.
struct World {
    session: Session,
    fresh: usize,
}

impl World {
    fn new() -> Self {
        let mut session = session();
        for branch in ["left", "right"] {
            support::act(&mut session, branch, Action::Move(create(branch, None))).unwrap();
        }
        Self { session, fresh: 0 }
    }

    fn step(&mut self, step: Step) -> Option<Result<(), Refused>> {
        let calls = Calls::of(&self.session);
        let (branch, command) = match step {
            Step::Outside { act, address } => {
                let open: Vec<Call> = calls.open().cloned().collect();
                let (natural, action) = match act {
                    Act::Close { call, outcome } => {
                        let call = pick(&open, call)?;
                        (call.branch.clone(), close(call.id, outcome))
                    }
                    act => {
                        let action = self.action(act, None, &[])?;
                        let target = match &action {
                            Action::Send(new) => new.branch.clone(),
                            Action::Move(to) => to.branch.clone(),
                            _ => unreachable!("outside steps send, move or close"),
                        };
                        (target, action)
                    }
                };
                let branch = address.map_or(natural, |branch| BRANCHES[branch].into());
                (branch, Command::Act(action))
            }
            Step::Dispatched { call } => {
                let open: Vec<Call> = calls.open().cloned().collect();
                let call = pick(&open, call)?;
                let dispatched = Command::Dispatched {
                    call: call.id,
                    attempt: 1,
                    executor: "executor".into(),
                };
                (call.branch, dispatched)
            }
            Step::Decide { decision, actions } => {
                let open: Vec<Call> = calls
                    .open()
                    .filter(|call| call.kind == DECIDE)
                    .cloned()
                    .collect();
                let decision = pick(&open, decision)?;
                let held = self.held(&decision.branch);
                let actions = actions
                    .into_iter()
                    .filter_map(|act| self.action(act, Some(&decision.branch), &held))
                    .collect();
                let decide = Command::Decide {
                    call: decision.id,
                    actions,
                };
                (decision.branch, decide)
            }
        };
        let at = Time(support::events(&self.session).len() as u64);
        match self.session.apply(at, &branch, command) {
            Ok(_) => Some(Ok(())),
            Err(Error::Refused(refused)) => Some(Err(refused)),
            Err(Error::Store(failed)) => panic!("{failed}"),
        }
    }

    fn action(
        &mut self,
        act: Act,
        deciding: Option<&BranchName>,
        held: &[CallId],
    ) -> Option<Action> {
        Some(match act {
            Act::Append => Action::Append {
                node: NodeId(self.fresh("n")),
                body: json!(null),
            },
            Act::Move {
                branch,
                tip,
                worker,
            } => Action::Move(Move {
                branch: BRANCHES[branch].into(),
                tip: tip.and_then(|node| pick(&self.nodes(), node)),
                worker: worker.then(|| "worker".into()),
            }),
            Act::Call(make) => Action::Call(self.new_call(make, deciding)),
            Act::Send(make) => Action::Send(self.new_call(make, deciding)),
            Act::Close { call, outcome } => close(pick(held, call)?, outcome),
        })
    }

    fn new_call(&mut self, make: Make, maker: Option<&BranchName>) -> NewCall {
        let nodes = maker.map(|maker| self.path(maker)).unwrap_or_default();
        let calls = Calls::of(&self.session);
        let ids: Vec<CallId> = calls.opened.iter().map(|call| call.id.clone()).collect();
        let repeated = make.repeat.and_then(|call| pick(&ids, call));
        let kind = KINDS[make.kind];
        let branch = match (kind, maker) {
            ("branch", _) | (_, None) => BRANCHES[make.branch].into(),
            (_, Some(maker)) => maker.clone(),
        };
        NewCall {
            id: repeated.unwrap_or_else(|| CallId(self.fresh("c"))),
            kind: kind.into(),
            branch,
            from: make.from.and_then(|node| pick(&nodes, node)),
            trace: None,
            body: json!(null),
            deadline: make.deadline.map(Time),
        }
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.fresh += 1;
        format!("{prefix}{}", self.fresh)
    }

    fn held(&self, branch: &BranchName) -> Vec<CallId> {
        let Some(branch) = self.session.store().branch(branch).unwrap() else {
            return Vec::new();
        };
        let held = branch
            .serving
            .iter()
            .chain(&branch.mailbox)
            .chain(&branch.open);
        held.map(|call| call.id.clone()).collect()
    }

    fn nodes(&self) -> Vec<NodeId> {
        let appended = support::events(&self.session)
            .into_iter()
            .filter_map(|event| match event {
                Event::NodeAppended { node, .. } => Some(node.id),
                _ => None,
            });
        appended.collect()
    }

    fn path(&self, branch: &BranchName) -> Vec<NodeId> {
        support::path(&self.session, &branch.0)
    }
}

fn close(call: CallId, outcome: usize) -> Action {
    Action::Close(Close::new(call, OUTCOMES[outcome]))
}

fn pick<T: Clone>(items: &[T], index: usize) -> Option<T> {
    (!items.is_empty()).then(|| items[index % items.len()].clone())
}

/// The session after each step that became a command.
fn run(steps: Vec<Step>) -> Vec<Session> {
    let mut world = World::new();
    steps
        .into_iter()
        .filter_map(|step| world.step(step).map(|_| support::snapshot(&world.session)))
        .collect()
}

fn count_by<K: std::hash::Hash + Eq>(keys: impl Iterator<Item = K>) -> HashMap<K, usize> {
    let mut counts = HashMap::new();
    for key in keys {
        *counts.entry(key).or_default() += 1;
    }
    counts
}

fn branches(session: &Session) -> impl Iterator<Item = Branch> {
    BRANCHES
        .iter()
        .filter_map(|name| session.store().branch(&(*name).into()).unwrap())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn replay_equals_live_state(steps in steps()) {
        for session in run(steps) {
            let replayed = support::replayed(support::events(&session));
            prop_assert_eq!(replayed.store(), session.store());
        }
    }

    #[test]
    fn a_refused_command_changes_nothing(steps in steps()) {
        let mut world = World::new();
        for step in steps {
            let before = world.session.store().clone();
            if let Some(Err(_)) = world.step(step) {
                prop_assert_eq!(world.session.store(), &before);
            }
        }
    }

    #[test]
    fn ids_never_repeat(steps in steps()) {
        for session in run(steps) {
            let events = support::events(&session);
            let ids = events.iter().filter_map(|event| match event {
                Event::CallOpened { call, .. } => Some(call.id.0.clone()),
                Event::NodeAppended { node, .. } => Some(node.id.0.clone()),
                _ => None,
            });
            let counts = count_by(ids);
            prop_assert!(counts.values().all(|&count| count == 1), "{:?}", counts);
        }
    }

    #[test]
    fn each_call_closes_at_most_once(steps in steps()) {
        for session in run(steps) {
            let closes = Calls::of(&session).closes;
            prop_assert!(closes.values().all(|&count| count == 1), "{:?}", closes);
        }
    }

    #[test]
    fn no_open_call_sits_under_a_closed_one(steps in steps()) {
        for session in run(steps) {
            let calls = Calls::of(&session);
            for call in calls.open() {
                if let Some(parent) = &call.parent {
                    prop_assert!(calls.is_open(parent), "{} is open under {}", call.id, parent);
                }
            }
        }
    }

    #[test]
    fn branches_hold_exactly_the_open_calls(steps in steps()) {
        for session in run(steps) {
            let open: HashSet<CallId> = Calls::of(&session).open().map(|call| call.id.clone()).collect();
            let mut held = HashSet::new();
            for branch in branches(&session) {
                let holds = branch.serving.iter().chain(&branch.mailbox).chain(&branch.deciding);
                held.extend(holds.chain(&branch.open).map(|call| call.id.clone()));
            }
            prop_assert_eq!(held, open);
        }
    }

    #[test]
    fn a_branch_serves_one_call_and_has_at_most_one_decision(steps in steps()) {
        for session in run(steps) {
            let calls = Calls::of(&session);
            let serving = count_by(calls.served().map(|call| call.branch.clone()));
            let deciding = calls.open().filter(|call| call.kind == DECIDE);
            let deciding = count_by(deciding.map(|call| call.branch.clone()));
            prop_assert!(serving.values().all(|&count| count == 1), "{:?}", serving);
            prop_assert!(deciding.values().all(|&count| count == 1), "{:?}", deciding);
        }
    }

    #[test]
    fn a_deadline_is_never_later_than_the_parents(steps in steps()) {
        for session in run(steps) {
            let calls = Calls::of(&session);
            for call in &calls.opened {
                let parent = call.parent.as_ref().and_then(|parent| calls.get(parent));
                if let Some(limit) = parent.and_then(|parent| parent.deadline) {
                    prop_assert!(call.deadline.is_some_and(|deadline| deadline <= limit));
                }
            }
        }
    }

    #[test]
    fn a_served_call_has_something_open_under_it_until_it_closes(steps in steps()) {
        for session in run(steps) {
            let calls = Calls::of(&session);
            for served in calls.served() {
                let under = calls.open().any(|call| call.parent.as_ref() == Some(&served.id));
                prop_assert!(under, "{} is served with nothing open under it", served.id);
            }
        }
    }

    #[test]
    fn no_branch_waits_on_itself(steps in steps()) {
        for session in run(steps) {
            let calls = Calls::of(&session);
            let waits = calls.open().filter(|call| call.kind == "branch" && call.parent.is_some());
            let waits: Vec<(&BranchName, &BranchName)> = waits
                .filter_map(|call| Some((call.maker.as_ref()?, &call.branch)))
                .collect();
            for (waiter, _) in &waits {
                let mut next = vec![*waiter];
                let mut seen = HashSet::new();
                while let Some(branch) = next.pop() {
                    if !seen.insert(branch) {
                        continue;
                    }
                    for (from, to) in &waits {
                        prop_assert!(*from != branch || to != waiter, "{} waits on itself", waiter);
                        if *from == branch {
                            next.push(to);
                        }
                    }
                }
            }
        }
    }
}
