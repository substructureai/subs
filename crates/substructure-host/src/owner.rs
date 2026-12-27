use serde::Serialize;
use substructure::Time;

/// Whose a session is. Opaque to the host, which only compares them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Owner {
    pub tenant: String,
    pub id: String,
}

/// A session, as a list of them shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub session: String,
    pub owner: String,
    /// When its last event was.
    pub at: Time,
    /// `running` while it has an open call, else how its last request from
    /// outside closed, or `None` if it had none.
    pub status: Option<String>,
}

/// Who sent a request, as the embedder's auth decides. The router reads it
/// from the request's extensions, and fails a request without one.
#[derive(Clone, Debug)]
pub enum Caller {
    /// Starts sessions as this owner, and reaches only its own.
    Owner(Owner),
    /// Reaches every session of this tenant, and starts one for an owner
    /// it names.
    Tenant(String),
}

impl Caller {
    pub fn tenant(&self) -> &str {
        match self {
            Caller::Owner(owner) => &owner.tenant,
            Caller::Tenant(tenant) => tenant,
        }
    }

    pub fn reaches(&self, owner: &Owner) -> bool {
        match self {
            Caller::Owner(caller) => caller == owner,
            Caller::Tenant(tenant) => tenant == &owner.tenant,
        }
    }
}
