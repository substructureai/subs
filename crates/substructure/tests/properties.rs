mod support;

use std::collections::HashMap;

use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use serde_json::json;
use substructure::{
    Action, Actor, BranchName, Call, CallId, Command, DECIDE, Event, Move, NewCall, NodeId,
    Outcome, Refused, Reply, Time,
};
use support::{actor, config, create};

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
    Append {
        answers: Option<usize>,
    },
    Move {
        branch: usize,
        tip: Option<usize>,
        worker: bool,
    },
    Call(Make),
    Send(Make),
    Reply {
        call: usize,
        outcome: usize,
        body: bool,
    },
    Cancel {
        call: usize,
    },
}

#[derive(Clone, Debug)]
enum Step {
    Outside(Act),
    Dispatched { call: usize },
    Decide { decision: usize, actions: Vec<Act> },
}

fn make() -> impl Strategy<Value = Make> {
    let kind = prop_oneof![2 => Just(0), 1 => Just(1), 2 => Just(2)];
    let deadline = option::of(0..100u64);
    let repeat = option::weighted(0.1, 0..8usize);
    let from = option::weighted(0.8, 0..8usize);
    (kind, 0..3usize, from, deadline, repeat).prop_map(|(kind, branch, from, deadline, repeat)| {
        Make {
            kind,
            branch,
            from,
            deadline,
            repeat,
        }
    })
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

fn reply() -> impl Strategy<Value = Act> {
    (0..8usize, 0..4usize, any::<bool>()).prop_map(|(call, outcome, body)| Act::Reply {
        call,
        outcome,
        body,
    })
}

fn cancel() -> impl Strategy<Value = Act> {
    (0..8usize).prop_map(|call| Act::Cancel { call })
}

fn action() -> impl Strategy<Value = Act> {
    prop_oneof![
        4 => option::of(0..8usize).prop_map(|answers| Act::Append { answers }),
        1 => moved(),
        4 => make().prop_map(Act::Call),
        1 => make().prop_map(|make| Act::Send(Make { from: None, ..make })),
        2 => reply(),
        1 => cancel(),
    ]
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let outside = prop_oneof![
        3 => make().prop_map(|make| Act::Send(Make { kind: 0, from: None, ..make })),
        1 => moved(),
        3 => reply(),
        1 => cancel(),
    ];
    let step = prop_oneof![
        4 => outside.prop_map(Step::Outside),
        1 => (0..8usize).prop_map(|call| Step::Dispatched { call }),
        4 => (0..4usize, vec(action(), 1..5))
            .prop_map(|(decision, actions)| Step::Decide { decision, actions }),
    ];
    vec(step, 1..80)
}

/// Turns generated steps into commands that name what the actor holds.
struct World {
    actor: Actor,
    fresh: usize,
}

impl World {
    fn new() -> Self {
        let mut actor = actor();
        for branch in ["left", "right"] {
            actor
                .apply(Time(0), Command::Act(Action::Move(create(branch, None))))
                .unwrap();
        }
        Self { actor, fresh: 0 }
    }

    fn step(&mut self, step: Step) -> Option<Result<(), Refused>> {
        let command = match step {
            Step::Outside(act) => Command::Act(self.action(act, None)?),
            Step::Dispatched { call } => Command::Dispatched {
                call: pick(&self.calls(), call)?,
                attempt: 1,
                executor: "executor".into(),
            },
            Step::Decide { decision, actions } => {
                let open: Vec<CallId> = self
                    .opened()
                    .filter(open_of_kind(&self.actor, DECIDE))
                    .map(|call| call.id.clone())
                    .collect();
                let call = pick(&open, decision)?;
                let branch = self.actor.call(&call)?.branch.clone();
                let actions = actions
                    .into_iter()
                    .filter_map(|act| self.action(act, Some(&branch)))
                    .collect();
                Command::Decide { call, actions }
            }
        };
        let at = Time(self.actor.log(0, None, None).count() as u64);
        Some(self.actor.apply(at, command).map(|_| ()))
    }

    fn action(&mut self, act: Act, deciding: Option<&BranchName>) -> Option<Action> {
        Some(match act {
            Act::Append { answers } => Action::Append {
                node: NodeId(self.fresh("n")),
                body: json!(null),
                answers: answers.and_then(|call| pick(&self.calls(), call)),
            },
            Act::Move {
                branch,
                tip,
                worker,
            } => Action::Move(self.moved(branch, tip, worker)),
            Act::Call(make) => Action::Call(self.new_call(make, deciding)),
            Act::Send(make) => Action::Send(self.new_call(make, None)),
            Act::Reply {
                call,
                outcome,
                body,
            } => Action::Reply(self.reply(call, outcome, body)?),
            Act::Cancel { call } => Action::Cancel {
                call: pick(&self.calls(), call)?,
            },
        })
    }

    fn new_call(&mut self, make: Make, maker: Option<&BranchName>) -> NewCall {
        let nodes = match maker {
            Some(maker) => self.path(maker),
            None => self.nodes(),
        };
        let repeated = make.repeat.and_then(|call| pick(&self.calls(), call));
        NewCall {
            id: repeated.unwrap_or_else(|| CallId(self.fresh("c"))),
            kind: KINDS[make.kind].into(),
            branch: BRANCHES[make.branch].into(),
            from: make.from.and_then(|node| pick(&nodes, node)),
            trace: None,
            body: json!(null),
            deadline: make.deadline.map(Time),
        }
    }

    fn moved(&self, branch: usize, tip: Option<usize>, worker: bool) -> Move {
        Move {
            branch: BRANCHES[branch].into(),
            tip: tip.and_then(|node| pick(&self.nodes(), node)),
            worker: worker.then(|| "worker".into()),
        }
    }

    fn reply(&self, call: usize, outcome: usize, body: bool) -> Option<Reply> {
        let open: Vec<CallId> = self
            .calls()
            .into_iter()
            .filter(|id| self.actor.outcome(id).is_none())
            .collect();
        Some(Reply {
            call: pick(&open, call)?,
            outcome: OUTCOMES[outcome],
            body: body.then(|| json!("reply")),
            usage: None,
        })
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.fresh += 1;
        format!("{prefix}{}", self.fresh)
    }

    fn opened(&self) -> impl Iterator<Item = &Call> {
        opened(&self.actor)
    }

    fn calls(&self) -> Vec<CallId> {
        self.opened().map(|call| call.id.clone()).collect()
    }

    fn nodes(&self) -> Vec<NodeId> {
        let appended = self
            .actor
            .log(0, None, None)
            .filter_map(|(_, fact)| match &fact.event {
                Event::NodeAppended { node, .. } => Some(node.id.clone()),
                _ => None,
            });
        appended.collect()
    }

    fn path(&self, branch: &BranchName) -> Vec<NodeId> {
        let tip = self
            .actor
            .branch(branch)
            .and_then(|branch| branch.tip.clone());
        let path = tip.map(|tip| self.actor.path(&tip)).unwrap_or_default();
        path.into_iter().map(|node| node.id.clone()).collect()
    }
}

fn pick<T: Clone>(items: &[T], index: usize) -> Option<T> {
    (!items.is_empty()).then(|| items[index % items.len()].clone())
}

fn opened(actor: &Actor) -> impl Iterator<Item = &Call> {
    actor
        .log(0, None, None)
        .filter_map(|(_, fact)| match &fact.event {
            Event::CallOpened { call } => Some(call),
            _ => None,
        })
}

fn open_of_kind<'a>(actor: &'a Actor, kind: &'a str) -> impl Fn(&&Call) -> bool + 'a {
    move |call| call.kind == kind && actor.outcome(&call.id).is_none()
}

/// The actor after each step that became a command.
fn run(steps: Vec<Step>) -> Vec<Actor> {
    let mut world = World::new();
    steps
        .into_iter()
        .filter_map(|step| world.step(step).map(|_| world.actor.clone()))
        .collect()
}

fn count_by<K: std::hash::Hash + Eq>(keys: impl Iterator<Item = K>) -> HashMap<K, usize> {
    let mut counts = HashMap::new();
    for key in keys {
        *counts.entry(key).or_default() += 1;
    }
    counts
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn replay_equals_live_state(steps in steps()) {
        for actor in run(steps) {
            let log = actor.log(0, None, None).map(|(_, fact)| fact.clone());
            prop_assert_eq!(Actor::replay(config(), log), actor);
        }
    }

    #[test]
    fn a_refused_command_changes_nothing(steps in steps()) {
        let mut world = World::new();
        for step in steps {
            let before = world.actor.clone();
            if let Some(Err(_)) = world.step(step) {
                prop_assert_eq!(&world.actor, &before);
            }
        }
    }

    #[test]
    fn each_call_closes_at_most_once(steps in steps()) {
        for actor in run(steps) {
            let closes = count_by(actor.log(0, None, None).filter_map(|(_, fact)| match &fact.event {
                Event::CallClosed { call, .. } => Some(call.clone()),
                _ => None,
            }));
            prop_assert!(closes.values().all(|&count| count == 1), "{:?}", closes);
        }
    }

    #[test]
    fn no_open_call_sits_under_a_closed_one(steps in steps()) {
        for actor in run(steps) {
            for call in opened(&actor).filter(|call| actor.outcome(&call.id).is_none()) {
                if let Some(parent) = &call.parent {
                    prop_assert_eq!(actor.outcome(parent), None, "{} is open", call.id);
                }
            }
        }
    }

    #[test]
    fn a_branch_never_serves_two_calls_at_once(steps in steps()) {
        for actor in run(steps) {
            let decided: Vec<&CallId> = opened(&actor)
                .filter(|call| call.kind == DECIDE)
                .filter_map(|call| call.parent.as_ref())
                .collect();
            let served = opened(&actor)
                .filter(|call| decided.contains(&&call.id) && actor.outcome(&call.id).is_none());
            let serving = count_by(served.map(|call| call.branch.clone()));
            prop_assert!(serving.values().all(|&count| count == 1), "{:?}", serving);
        }
    }

    #[test]
    fn a_branch_has_at_most_one_open_decision(steps in steps()) {
        for actor in run(steps) {
            let deciding = opened(&actor).filter(open_of_kind(&actor, DECIDE));
            let decisions = count_by(deciding.map(|call| call.branch.clone()));
            prop_assert!(decisions.values().all(|&count| count == 1), "{:?}", decisions);
        }
    }

    #[test]
    fn a_deadline_is_never_later_than_the_parents(steps in steps()) {
        for actor in run(steps) {
            for call in opened(&actor) {
                let parent = call.parent.as_ref().and_then(|parent| actor.call(parent));
                if let Some(limit) = parent.and_then(|parent| parent.deadline) {
                    prop_assert!(call.deadline.is_some_and(|deadline| deadline <= limit));
                }
            }
        }
    }

    #[test]
    fn an_open_call_made_from_a_node_stays_on_its_makers_path(steps in steps()) {
        for actor in run(steps) {
            for call in actor.open_calls() {
                let (Some(from), Some(parent)) = (&call.from, &call.parent) else {
                    continue;
                };
                let maker = &actor.call(parent).unwrap().branch;
                let tip = actor.branch(maker).unwrap().tip.clone();
                let path = tip.map(|tip| actor.path(&tip)).unwrap_or_default();
                prop_assert!(path.iter().any(|node| &node.id == from), "{}", call.id);
            }
        }
    }

    #[test]
    fn a_served_call_has_something_open_under_it_until_it_closes(steps in steps()) {
        for actor in run(steps) {
            let served = opened(&actor)
                .filter(|call| call.kind == DECIDE)
                .filter_map(|call| call.parent.as_ref())
                .filter(|served| actor.outcome(served).is_none());
            for served in served {
                let under = actor.open_calls().any(|call| call.parent.as_ref() == Some(served));
                prop_assert!(under, "{} is served with nothing open under it", served);
            }
        }
    }

    #[test]
    fn no_waiting_branch_call_targets_a_branch_serving_its_ancestor(steps in steps()) {
        for actor in run(steps) {
            for call in actor.open_calls().filter(|call| call.kind == "branch") {
                let served = actor.branch(&call.branch).unwrap().serving.as_ref();
                let mut ancestor = call.parent.as_ref();
                while let Some(id) = ancestor {
                    prop_assert_ne!(Some(id), served, "{} waits on {}", call.id, call.branch);
                    ancestor = actor.call(id).unwrap().parent.as_ref();
                }
            }
        }
    }
}
