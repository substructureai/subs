use std::fmt;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

macro_rules! id {
    ($name:ident) => {
        #[derive(
            Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl From<&str> for $name {
            fn from(id: &str) -> Self {
                Self(id.to_owned())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id!(NodeId);
id!(CallId);
id!(BranchName);
id!(Id);

/// Calls and nodes share one id space.
impl From<&CallId> for Id {
    fn from(id: &CallId) -> Self {
        Self(id.0.clone())
    }
}

impl From<&NodeId> for Id {
    fn from(id: &NodeId) -> Self {
        Self(id.0.clone())
    }
}

/// Milliseconds since the Unix epoch.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Time(pub u64);

impl Time {
    pub fn now() -> Self {
        let since_epoch = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
        Self(since_epoch.as_millis() as u64)
    }
}

/// An index into an actor's log.
pub type Position = usize;

/// A decision's id: its log position, scrambled with splitmix64 at
/// `step`. One-to-one in position at each step, and in step at each
/// position. The actor steps on while an id is taken.
pub fn decision_id(position: Position, step: u64) -> CallId {
    let gamma = 0x9e37_79b9_7f4a_7c15_u64;
    let mut mixed = (position as u64).wrapping_add(gamma.wrapping_mul(step + 1));
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    CallId(format!("{:016x}", mixed ^ (mixed >> 31)))
}
