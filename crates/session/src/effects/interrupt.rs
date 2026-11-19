use super::{KindSpec, Outcome, Settle};
use crate::caller::Caller;
use crate::command::SessionError;
use crate::cx::Cx;
use crate::decision::Trigger;
use crate::events::{DecisionQueued, EventPayload, InterruptResumed};
use crate::state::{BranchId, EffectKind, SessionState};

/// A question to a person. A resume settles it.
pub struct InterruptSpec;

impl KindSpec for InterruptSpec {
    fn kind(&self) -> EffectKind {
        EffectKind::Interrupt
    }

    fn authorize(
        &self,
        state: &SessionState,
        id: &str,
        caller: &Caller,
    ) -> Result<(), SessionError> {
        state.ensure_owns_session(caller)?;
        match state.open_interrupt(id) {
            Some(open)
                if SessionState::caller_interrupt_origin(caller).privilege()
                    < open.origin.privilege() =>
            {
                Err(SessionError::SessionAccessDenied)
            }
            _ => Ok(()),
        }
    }

    fn resolve(
        &self,
        state: &SessionState,
        id: &str,
        _attempt: Option<u32>,
        _caller: &Caller,
    ) -> Result<Settle, SessionError> {
        Ok(match state.tracking(EffectKind::Interrupt, id) {
            Some(t) if t.is_unsettled() => Settle::Live,
            _ => Settle::Drop,
        })
    }

    fn settle(&self, state: &Cx<'_>, id: &str, outcome: Outcome) -> Vec<EventPayload> {
        let (Outcome::Resumed { payload }, Some(open)) = (outcome, state.open_interrupt(id)) else {
            return Vec::new();
        };
        let parked_head = state
            .on(&BranchId::MAIN)
            .anchor_on_path(open.anchor.as_deref());
        let branch = Some(open.branch.clone()).filter(|b| state.open_run(b).is_some());
        let mut events = vec![EventPayload::InterruptResumed(InterruptResumed {
            node: None,
            interrupt_id: id.to_string(),
            payload: payload.clone(),
        })];
        let trigger = Trigger::InterruptResumed {
            interrupt_id: id.to_string(),
            payload,
        };
        if branch.is_some() || parked_head {
            events.push(EventPayload::DecisionQueued(DecisionQueued {
                id: state.next_id(),
                trigger,
                branch: branch.and_then(|b| b.name().map(str::to_string)),
                anchor: None,
            }));
        }
        events
    }

    fn dispatch(&self, _state: &Cx<'_>, _id: &str) -> Vec<EventPayload> {
        Vec::new()
    }

    fn voids_when_missing(&self) -> bool {
        false
    }
}
