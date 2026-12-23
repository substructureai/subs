use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use substructure_volumes::{Caller, Can, Connect, Error, Metadata, Reach, Volumes};
use substructure_volumes_mcp::{BYTES, Host, LINES, Opened};
use tokio::sync::OnceCell;

/// How long a connection lasts, in ms: past any one run of the program.
const LASTS: u64 = 365 * 24 * 60 * 60 * 1000;

/// The one person whose files these are, on their own machine.
const PERSON: &str = "local";

/// Them, as one who is signed in.
pub async fn person(all: &Volumes) -> Result<Caller, Error> {
    Ok(Caller::Person(all.person(PERSON).await?))
}

/// The volumes on this machine, for one agent, whose own is `name`.
pub struct Local {
    pub all: Volumes,
    /// The port pages are at.
    pub port: u16,
    name: String,
    agent: OnceCell<Caller>,
}

impl Local {
    /// Volume `name` is made when it is first used, if there is none.
    pub fn new(all: Volumes, name: String, port: u16) -> Self {
        Self {
            all,
            port,
            name,
            agent: OnceCell::new(),
        }
    }

    /// Says what the agent is, as history names it, unless it has been.
    pub async fn is(&self, client: &str) -> Result<&Caller, Error> {
        let connect = async || {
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
            Ok(Caller::Agent(made.connection))
        };
        self.agent.get_or_try_init(connect).await
    }
}

#[async_trait]
impl Host for Local {
    async fn open(&self, name: Option<&str>, _: &[&str]) -> Result<Opened, String> {
        let say = |error: Error| error.to_string();
        let caller = self.is("an agent").await.map_err(say)?.clone();
        let name = name.unwrap_or(&self.name);
        let volume = if name == self.name {
            let none = Metadata::default();
            let own = self.all.find_or_create(&caller, name, none).await;
            own.map_err(say)?.id
        } else {
            let all = self.all.list(&caller, Metadata::default()).await;
            let all = all.map_err(say)?;
            match all.iter().find(|volume| volume.name == name) {
                Some(volume) => volume.id.clone(),
                None => {
                    let names: Vec<_> = all.iter().map(|volume| volume.name.as_str()).collect();
                    let names = names.join(", ");
                    return Err(format!("no volume is named {name}. There are: {names}"));
                }
            }
        };
        Ok(Opened {
            all: self.all.clone(),
            caller,
            volume,
            metadata: Metadata::default(),
            lines: Some(LINES),
            bytes: BYTES,
        })
    }
}
