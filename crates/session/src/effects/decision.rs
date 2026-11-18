use super::{fail, mismatched, resolve_pending, KindSpec, Outcome, Settle, SettleError};
use crate::command::SessionError;
use crate::cx::Cx;
use crate::decision::Trigger;
use crate::events::*;
use crate::protocol::EffectStatus;
use crate::protocol::QueueMode;
use crate::schedule::Dep;
use crate::state::View;
use crate::state::{DecisionPark, EffectKind, QueueEntry, SessionState};
use crate::Caller;

pub struct DecisionSpec;

impl KindSpec for DecisionSpec {
    fn kind(&self) -> EffectKind {
        EffectKind::Decision
    }

    fn authorize(
        &self,
        _state: &SessionState,
        _id: &str,
        caller: &Caller,
    ) -> Result<(), SessionError> {
        SessionState::ensure_worker_or_system(caller)
    }

    fn resolve(
        &self,
        state: &SessionState,
        id: &str,
        _attempt: Option<u32>,
        _caller: &Caller,
    ) -> Result<Settle, SessionError> {
        Ok(resolve_pending(state.tracking(EffectKind::Decision, id)))
    }

    fn settle(&self, state: &Cx<'_>, id: &str, outcome: Outcome) -> Vec<EventPayload> {
        match outcome {
            Outcome::Error(e) => fail(self, state, id, &e),
            other => mismatched(self.kind(), &other),
        }
    }

    fn errored(&self, _state: &SessionState, id: &str, e: &SettleError) -> Option<EventPayload> {
        Some(EventPayload::DecisionErrored(DecisionErrored {
            node: None,
            id: id.to_string(),
            error: e.error.clone(),
            retryable: e.retryable,
        }))
    }

    fn terminal(&self, state: &Cx<'_>, id: &str, e: &SettleError) -> Vec<EventPayload> {
        if let Some(branch) = state.decision_branch(id).name() {
            return state.finish_branch(
                state.ids(),
                branch,
                serde_json::Value::Null,
                Some(e.error.clone()),
            );
        }
        let joined = state.worker_decision(id).is_some_and(|d| {
            matches!(d.trigger, Trigger::ClientAction { .. })
                && !d
                    .turn
                    .as_ref()
                    .is_some_and(|t| d.trigger.owns_turn(id, &t.id))
        });
        if joined {
            return Vec::new();
        }
        state.fail_run(&e.error)
    }

    fn requeues_on_retry(&self) -> bool {
        false
    }

    fn resend(&self, state: &Cx<'_>, id: &str) -> Vec<EventPayload> {
        own_turn_started(state, id)
            .into_iter()
            .chain([EventPayload::DecisionDispatched(DecisionDispatched {
                node: None,
                id: id.to_string(),
                keeps_turn: keeps_turn(state, id),
            })])
            .collect()
    }

    fn voids_when_missing(&self) -> bool {
        false
    }

    fn park(&self, state: &View, id: &str) -> Option<Dep> {
        let park = state
            .worker_decision(id)
            .and_then(|d| state.decision_park(&d.trigger))?;
        Some(match park {
            DecisionPark::Interrupt(i) => Dep::InterruptResumed {
                interrupt_id: i.interrupt_id.clone(),
            },
            DecisionPark::Turn(turn_id) => Dep::TurnSettled {
                turn_id: turn_id.to_string(),
            },
            DecisionPark::Work(EffectKind::Decision, id) => Dep::DecisionSettled {
                decision_id: id.to_string(),
            },
            DecisionPark::Work(kind, id) => Dep::WorkSettled {
                kind,
                id: id.to_string(),
            },
        })
    }

    fn deps(&self, state: &View, entry: &QueueEntry) -> Vec<Dep> {
        let lane = state.lane(state.decision_branch(&entry.id));
        let mut deps: Vec<Dep> = state
            .effects_of(EffectKind::Decision)
            .filter(|e| {
                let Some(wd) = e.decision() else { return false };
                (e.tracking.status() == EffectStatus::Pending && state.lane(&wd.branch) == lane)
                    || (matches!(wd.trigger, Trigger::SessionStart)
                        && e.tracking.status() == EffectStatus::RetryScheduled
                        && e.id != entry.id)
            })
            .map(|e| Dep::DecisionSettled {
                decision_id: e.id.clone(),
            })
            .collect();
        let branch = state.decision_branch(&entry.id);
        deps.extend(super::connector::owed(state.on(branch)));
        deps.sort_by_key(Dep::label);
        deps.dedup();
        deps
    }

    fn dispatch(&self, state: &Cx<'_>, id: &str) -> Vec<EventPayload> {
        let Some(decision) = state.worker_decision(id) else {
            return vec![state.decision_dropped(id)];
        };
        let mut events = Vec::new();
        if let Some(turn_id) = decision.trigger.deferred_turn_id() {
            if state.turn_completed(turn_id) {
                return vec![state.decision_dropped(id)];
            }
            events.push(EventPayload::TurnStarted(TurnStarted {
                turn_id: turn_id.to_string(),
                metadata: decision.trigger.turn_metadata(),
            }));
        } else {
            events.extend(own_turn_started(state, id));
            events.extend(turn_joined(state, &decision.trigger));
        }
        events.push(EventPayload::DecisionDispatched(DecisionDispatched {
            node: None,
            id: id.to_string(),
            keeps_turn: keeps_turn(state, id),
        }));
        events
    }
}

fn keeps_turn(state: &View, id: &str) -> bool {
    state
        .worker_decision(id)
        .and_then(|d| d.turn.as_ref())
        .is_some_and(|t| !state.turn_completed(&t.id))
}

fn own_turn_started(state: &View, id: &str) -> Option<EventPayload> {
    let decision = state.worker_decision(id)?;
    let completed = |turn: &str| state.turn_completed(turn);
    if decision.turn.as_ref().is_some_and(|t| !completed(&t.id)) {
        return None;
    }
    let turn_id = decision.trigger.own_turn(id, state.turn.is_none())?;
    let turn_id = match completed(&turn_id) {
        true => crate::decision::spare_turn_id(id),
        false => turn_id,
    };
    Some(EventPayload::TurnStarted(TurnStarted {
        turn_id,
        metadata: decision.trigger.turn_metadata(),
    }))
}

fn turn_joined(state: &SessionState, trigger: &Trigger) -> Option<EventPayload> {
    let Trigger::ClientMessage {
        queue: QueueMode::Join,
        turn_id,
        metadata,
        ..
    } = trigger
    else {
        return None;
    };
    Some(EventPayload::TurnJoined(TurnJoined {
        turn_id: state.active_turn_id()?.to_string(),
        next_turn_id: turn_id.clone(),
        metadata: metadata.clone(),
    }))
}

impl SessionState {
    pub fn decision_dropped(&self, id: &str) -> EventPayload {
        let messages = match self.worker_decision(id).map(|d| &d.trigger) {
            Some(Trigger::ClientMessage { messages, .. }) => {
                messages.iter().filter_map(|m| m.id.clone()).collect()
            }
            _ => Vec::new(),
        };
        EventPayload::DecisionDropped(DecisionDropped {
            id: id.to_string(),
            messages,
            node: None,
            reason: Default::default(),
        })
    }

    pub fn drop_queued_decisions(&self) -> Vec<EventPayload> {
        self.queued_decisions()
            .into_iter()
            .filter(|e| !self.detached(&e.branch))
            .filter(|e| e.decision().is_none_or(|d| d.trigger.is_turn_work()))
            .map(|e| self.decision_dropped(&e.id))
            .collect()
    }
}
