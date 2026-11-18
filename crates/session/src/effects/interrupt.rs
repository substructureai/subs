use super::{KindSpec, Outcome};
use crate::cx::Cx;
use crate::events::EventPayload;
use crate::state::EffectKind;

/// A question to a person. It is answered by a resume, not dispatched.
pub struct InterruptSpec;

impl KindSpec for InterruptSpec {
    fn kind(&self) -> EffectKind {
        EffectKind::Interrupt
    }

    fn settle(&self, _state: &Cx<'_>, _id: &str, _outcome: Outcome) -> Vec<EventPayload> {
        Vec::new()
    }

    fn dispatch(&self, _state: &Cx<'_>, _id: &str) -> Vec<EventPayload> {
        Vec::new()
    }

    fn voids_when_missing(&self) -> bool {
        false
    }
}
