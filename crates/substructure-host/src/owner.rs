use serde::Serialize;

/// Whose a session is. Opaque to the host, which only compares them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Owner {
    pub tenant: String,
    pub id: String,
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
