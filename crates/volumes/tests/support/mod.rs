#![allow(dead_code)]

use substructure_volumes::{
    Caller, Can, Change, Changed, Connect, Edit, Error, MAIN, Metadata, Of, Reach, Volumes,
};
use tempfile::TempDir;

/// The most bytes in a file.
pub const MAX: u64 = 1000;

pub fn none() -> Metadata {
    Metadata::default()
}

/// Team Acme, with its admin Dana and members Ana and Ben, and its bot,
/// which keeps a group of a channel Ana and Ben are in.
pub struct Acme {
    pub all: Volumes,
    pub team: String,
    pub dana: Caller,
    pub ana: Caller,
    pub ben: Caller,
    pub bot: String,
    pub bot_agent: Caller,
    pub channel: String,
    _dir: TempDir,
}

pub fn id(caller: &Caller) -> &str {
    match caller {
        Caller::Person(id) | Caller::Agent(id) => id,
    }
}

pub async fn acme() -> Acme {
    let dir = tempfile::tempdir().unwrap();
    let all = Volumes::open(dir.path().join("files.db"), MAX).unwrap();
    let dana = person(&all, "Dana").await;
    let ana = person(&all, "Ana").await;
    let ben = person(&all, "Ben").await;
    let team = all.add_team(&dana, "Acme").await.unwrap();
    for member in [&ana, &ben] {
        all.set_member(&dana, &team, id(member), Some(false))
            .await
            .unwrap();
    }
    all.link(id(&ana), "slack:U1").await.unwrap();
    all.link(id(&ben), "slack:U2").await.unwrap();
    let bot = all.add_bot(&dana, "beans", &team).await.unwrap();
    let bot_agent = agent(&all, &dana, &bot, Can::Manage, Reach::Everything).await;
    let channel = all.set_group(&bot_agent, "C1", "#support", &["slack:U1", "slack:U2"]);
    let channel = channel.await.unwrap();
    Acme {
        all,
        team,
        dana,
        ana,
        ben,
        bot,
        bot_agent,
        channel,
        _dir: dir,
    }
}

pub async fn person(all: &Volumes, name: &str) -> Caller {
    Caller::Person(all.add_person(name).await.unwrap())
}

pub fn connect(acts_as: &str, can: Can, reach: Reach) -> Connect {
    Connect {
        name: "agent".into(),
        acts_as: acts_as.into(),
        person: None,
        can,
        reach,
        expires: None,
    }
}

/// An agent `by` connects to act as `acts_as`.
pub async fn agent(all: &Volumes, by: &Caller, acts_as: &str, can: Can, reach: Reach) -> Caller {
    let made = all.connect(by, connect(acts_as, can, reach)).await.unwrap();
    all.agent(&made.secret).await.unwrap()
}

impl Acme {
    /// A new chat in the channel: its agent, and the volume it made.
    pub async fn chat(&self) -> (Caller, String) {
        let reach = Reach::Only(Vec::new());
        let agent = agent(
            &self.all,
            &self.bot_agent,
            &self.channel,
            Can::Manage,
            reach,
        )
        .await;
        let made = self.all.create(&agent, "chat", None, none()).await.unwrap();
        (agent, made.id)
    }

    /// A volume of the team's that Ana made.
    pub async fn anas(&self, name: &str) -> String {
        let made = self
            .all
            .create(&self.ana, name, Some(&self.team), none())
            .await;
        made.unwrap().id
    }

    /// Changes what is at `main`, and moves it there, by `by` or whoever
    /// else can.
    pub async fn change(&self, by: &Caller, of: &str, change: Change) -> Result<Changed, Error> {
        let made = self.all.change(by, of, MAIN, vec![change], none()).await?;
        for who in [by, &self.ana, &self.bot_agent] {
            let moved = self.all.merge(who, of, &made.snapshot, MAIN, none());
            if moved.await.is_ok() {
                return Ok(made);
            }
        }
        panic!("nobody moved main to {}", made.snapshot);
    }

    pub async fn write(&self, by: &Caller, of: &str, path: &str, text: &str) -> Changed {
        self.change(by, of, write(path, text)).await.unwrap()
    }

    pub async fn text(&self, by: &Caller, of: &str, path: &str) -> Result<String, Error> {
        self.text_at(by, of, MAIN, path).await
    }

    pub async fn text_at(
        &self,
        by: &Caller,
        of: &str,
        at: &str,
        path: &str,
    ) -> Result<String, Error> {
        let read = self.all.read(by, of, at, path).await?;
        Ok(String::from_utf8(read.bytes).unwrap())
    }

    /// Whether `by` finds nothing at all of volume `of`: in it, or
    /// listed.
    pub async fn hidden(&self, by: &Caller, of: &str) -> bool {
        let listed = self.all.list(by, none()).await.unwrap();
        let read = self.all.files_in(by, of, MAIN, "", None).await;
        let merge = self.all.merge(by, of, MAIN, MAIN, none()).await;
        !listed.iter().any(|found| found.id == of) && gone(&read, of) && gone(&merge, of)
    }
}

pub fn copy(from: &str, of: Option<(&Caller, &str, &str)>, to: &str) -> Change {
    Change::Copy {
        from: from.into(),
        of: of.map(|(caller, volume, at)| Of {
            caller: caller.clone(),
            volume: volume.into(),
            at: at.into(),
        }),
        to: to.into(),
    }
}

pub fn delete(path: &str) -> Change {
    Change::Delete { path: path.into() }
}

/// Whether `result` says `of` does not exist.
pub fn gone<T>(result: &Result<T, Error>, of: &str) -> bool {
    matches!(result, Err(Error::NotFound(id)) if id == of)
}

pub fn write(path: &str, text: &str) -> Change {
    Change::Write {
        path: path.into(),
        bytes: text.into(),
        mime: None,
    }
}

pub fn edit(path: &str, old: &str, new: &str) -> Change {
    Change::Edit {
        path: path.into(),
        edits: vec![Edit {
            old: old.into(),
            new: new.into(),
            all: false,
        }],
    }
}
