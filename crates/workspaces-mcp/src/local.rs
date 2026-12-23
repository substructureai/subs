use std::time::{SystemTime, UNIX_EPOCH};

use substructure_workspaces::{
    Caller, Can, Connect, Error, Metadata, Reach, Workspace, Workspaces,
};
use tokio::sync::OnceCell;

/// How long a connection lasts, in ms: past any one run of the program.
const LASTS: u64 = 365 * 24 * 60 * 60 * 1000;

/// The one person whose files these are, on their own machine.
const PERSON: &str = "local";

/// Them, as one who is signed in.
pub async fn person(all: &Workspaces) -> Result<Caller, Error> {
    Ok(Caller::Person(all.person(PERSON).await?))
}

/// The workspace an agent on this machine works in.
pub struct Local {
    pub all: Workspaces,
    name: String,
    opened: OnceCell<Opened>,
}

/// The agent's connection, and the workspace it opened.
#[derive(Clone)]
pub struct Opened {
    pub agent: Caller,
    pub workspace: String,
}

impl Local {
    /// The workspace named `name`, which is made if there is none.
    pub fn new(all: Workspaces, name: String) -> Self {
        Self {
            all,
            name,
            opened: OnceCell::new(),
        }
    }

    /// Opens the workspace for the agent `client`, as history names it, the
    /// first time.
    pub async fn open(&self, client: &str) -> Result<&Opened, Error> {
        let open = async || {
            let person = self.all.person(PERSON).await?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let connect = Connect {
                name: client.to_owned(),
                acts_as: person.clone(),
                person: None,
                can: Can::Manage,
                reach: Reach::Everything,
                expires: Some(now.as_millis() as u64 + LASTS),
            };
            let made = self.all.connect(&Caller::Person(person), connect).await?;
            let agent = Caller::Agent(made.connection);
            let workspace = self.workspace(&agent).await?;
            Ok(Opened { agent, workspace })
        };
        self.opened.get_or_try_init(open).await
    }

    /// The workspace's id, for one who can make it if there is none.
    pub async fn workspace(&self, caller: &Caller) -> Result<String, Error> {
        if let Some(found) = self.find(caller).await? {
            return Ok(found.id);
        }
        let none = Metadata::default();
        let made = self.all.create(caller, &self.name, None, none).await?;
        // Another program may have made it at once: both open the first.
        let first = self.find(caller).await?;
        Ok(first.map_or(made.id, |first| first.id))
    }

    async fn find(&self, agent: &Caller) -> Result<Option<Workspace>, Error> {
        let all = self.all.list(agent, Metadata::default()).await?.into_iter();
        let mut named: Vec<_> = all
            .filter(|workspace| workspace.name == self.name)
            .collect();
        named.sort_by(|one, other| one.id.cmp(&other.id));
        Ok(named.into_iter().next())
    }
}
