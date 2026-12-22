use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::json;
use substructure::Time;
use substructure_files::{Entry, Error as Files};
use substructure_host::{Owner, Run};
use substructure_workspaces::{
    Caller, Can, Change, Changed, Connect, Error, Metadata, Reach, Version, Workspaces,
};

use crate::error::say;
use crate::files::Shelf;

/// What each version a session makes is marked with: its session, the
/// request from outside it was made for, and the branch and the step that
/// made it.
const SESSION: &str = "subs.session";
const REQUEST: &str = "subs.request";
const BRANCH: &str = "subs.branch";
const STEP: &str = "subs.step";

/// How long a connection lasts, and how long before its end another is
/// made, in ms.
const LASTS: u64 = 24 * 60 * 60 * 1000;
const RENEWED: u64 = 60 * 60 * 1000;

/// A workspace at a version, as a path's config keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct At {
    pub id: String,
    pub version: u64,
}

/// Every session's files: a workspace for each, its owner's. The one part
/// of the agent that knows where workspaces are.
#[derive(Clone)]
pub struct Spaces {
    all: Workspaces,
    /// Each owner's connection, and when it ends.
    agents: Arc<Mutex<HashMap<String, (Caller, u64)>>>,
}

/// A workspace as it was at a version, or with none, no files.
#[derive(Clone)]
pub struct Snapshot {
    all: Workspaces,
    agent: Caller,
    at: Option<At>,
}

/// The files one decision works on: its path's workspace, which it makes
/// once it keeps a file.
///
/// What it changes is saved before the log says so. So each change is
/// marked with its step: a decision run again after a crash finds what it
/// did, and does not do it twice.
pub struct Space {
    now: Snapshot,
    session: String,
    request: String,
    branch: String,
    decision: String,
    /// How many steps it has taken.
    steps: usize,
    /// The versions after the one its path had.
    later: Vec<Version>,
}

impl Spaces {
    pub fn new(all: Workspaces) -> Self {
        Self {
            all,
            agents: Arc::default(),
        }
    }

    /// The files at `at` for the decision `run` asks for, as they are now:
    /// see [`Space::sync`].
    pub async fn open(&self, run: &Run, at: Option<At>) -> Result<Space, String> {
        let mut space = Space {
            now: Snapshot {
                all: self.all.clone(),
                agent: self.agent(&run.owner).await.map_err(say)?,
                at,
            },
            session: run.session.clone(),
            request: run.call.root.0.clone(),
            branch: run.call.branch.0.clone(),
            decision: run.call.id.0.clone(),
            steps: 0,
            later: Vec::new(),
        };
        space.sync().await.map_err(say)?;
        Ok(space)
    }

    /// An agent with the access of `owner`.
    async fn agent(&self, owner: &Owner) -> Result<Caller, Error> {
        let name = person(owner);
        let now = Time::now().0;
        let known = {
            let agents = self.agents.lock().unwrap_or_else(PoisonError::into_inner);
            agents.get(&name).cloned()
        };
        if let Some((agent, _)) = known.filter(|(_, ends)| *ends > now + RENEWED) {
            return Ok(agent);
        }
        let person = self.all.person(&name).await?;
        let ends = now + LASTS;
        let connect = Connect {
            name: "subs".into(),
            acts_as: person.clone(),
            person: None,
            can: Can::Manage,
            reach: Reach::Everything,
            expires: Some(ends),
        };
        let made = self.all.connect(&Caller::Person(person), connect).await?;
        let agent = Caller::Agent(made.connection);
        let mut agents = self.agents.lock().unwrap_or_else(PoisonError::into_inner);
        agents.insert(name, (agent.clone(), ends));
        Ok(agent)
    }
}

/// The name workspaces know `owner` by, no other's.
pub fn person(owner: &Owner) -> String {
    json!(["subs", owner.tenant, owner.id]).to_string()
}

impl Snapshot {
    pub async fn list(
        &self,
        path: &str,
        glob: Option<&str>,
    ) -> Result<Vec<(String, Entry)>, Error> {
        match &self.at {
            Some(at) => {
                let version = Some(at.version);
                let listed = self.all.files_in(&self.agent, &at.id, path, glob, version);
                listed.await
            }
            None if substructure_files::clean(path)?.is_empty() => Ok(Vec::new()),
            None => Err(Files::NotFound(path.to_owned()).into()),
        }
    }

    pub async fn read(&self, path: &str) -> Result<(Entry, Vec<u8>), Error> {
        let Some(at) = &self.at else {
            return Err(Files::NotFound(path.to_owned()).into());
        };
        let version = Some(at.version);
        let read = self.all.read(&self.agent, &at.id, path, version).await?;
        Ok((read.entry, read.bytes))
    }

    /// The file at `path`, if there is one.
    pub async fn find(&self, path: &str) -> Result<Option<(Entry, Vec<u8>)>, Error> {
        match self.read(path).await {
            Ok(found) => Ok(Some(found)),
            Err(Error::Files(Files::NotFound(_))) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn version(&self, version: u64) -> Self {
        let at = self.at.clone().map(|at| At { version, ..at });
        Self { at, ..self.clone() }
    }
}

impl Space {
    /// The workspace, and its version now.
    pub fn at(&self) -> Option<&At> {
        self.now.at.as_ref()
    }

    /// The files as they were at `at`.
    pub fn snapshot(&self, at: Option<At>) -> Snapshot {
        Snapshot {
            at,
            ..self.now.clone()
        }
    }

    /// Makes the workspace if there is none.
    pub async fn make(&mut self) -> Result<(), Error> {
        if self.now.at.is_some() {
            return Ok(());
        }
        let step = self.step();
        self.now.at = Some(self.make_as(&step, None).await?);
        self.sync().await
    }

    /// Adds a file to directory `dir`, under a free name if another has
    /// `name`. Its path.
    pub async fn add(
        &mut self,
        dir: &str,
        name: &str,
        bytes: Vec<u8>,
        mime: &str,
    ) -> Result<String, Error> {
        self.make().await?;
        let step = self.step();
        if let Some(done) = self.done(&step) {
            return Ok(done.path.clone());
        }
        loop {
            let add = Change::Add {
                dir: dir.to_owned(),
                name: name.to_owned(),
                bytes: bytes.clone(),
                mime: Some(mime.to_owned()),
            };
            if let Some(added) = self.change(add, &step).await? {
                return Ok(added.path);
            }
        }
    }

    /// Moves to the latest version, if each since the path's is of this
    /// request, or was not made by a session: the edits of people, and of
    /// the request's other branches, its subagents, are in it.
    ///
    /// One of another request, or one this branch made that its path does
    /// not have, is of a path that forked from this one or was reset, or
    /// of a decision that was refused. Then these are the files of a new
    /// workspace, a fork at the path's version.
    async fn sync(&mut self) -> Result<(), Error> {
        while let Some(at) = self.now.at.clone() {
            let later = self.now.all.since(&self.now.agent, &at.id, at.version);
            let later = later.await?;
            if later.iter().all(|version| self.shares(&version.metadata)) {
                let version = later.last().map_or(at.version, |last| last.number);
                self.now.at = Some(At { version, ..at });
                self.later.extend(later);
                break;
            }
            let step = self.step();
            self.later.clear();
            self.now.at = Some(self.make_as(&step, Some(&at)).await?);
        }
        Ok(())
    }

    /// Whether a version so marked is one this path goes on from.
    fn shares(&self, mark: &Metadata) -> bool {
        let Some(request) = mark.get(REQUEST) else {
            return true;
        };
        let decision = mark.get(STEP).and_then(|step| step.split('/').next());
        request == self.request
            && (mark.get(BRANCH) != Some(&self.branch) || decision == Some(&self.decision))
    }

    /// The workspace step `step` makes, empty or a fork of `from`, or made
    /// before a crash, at its start.
    async fn make_as(&self, step: &str, from: Option<&At>) -> Result<At, Error> {
        let (all, agent) = (&self.now.all, &self.now.agent);
        let mark = Metadata::from([(SESSION, self.session.as_str()), (STEP, step)]);
        let made = match all.list(agent, mark.clone()).await?.pop() {
            Some(made) => made,
            None => {
                let name = &self.session;
                match from {
                    Some(at) => {
                        let version = Some(at.version);
                        all.fork(agent, &at.id, version, name, mark).await?
                    }
                    None => all.create(agent, name, None, mark).await?,
                }
            }
        };
        Ok(At {
            id: made.id,
            version: 0,
        })
    }

    /// Makes `change` to the version now. If it is no longer the latest,
    /// makes none, and moves to the latest.
    async fn change(&mut self, change: Change, step: &str) -> Result<Option<Changed>, Error> {
        let Some(at) = self.now.at.as_mut() else {
            return Ok(None);
        };
        let mark = Metadata::from([
            (SESSION, self.session.as_str()),
            (REQUEST, &self.request),
            (BRANCH, &self.branch),
            (STEP, step),
        ]);
        let (all, agent) = (&self.now.all, &self.now.agent);
        let changed = all.change(agent, &at.id, change, mark, Some(at.version));
        match changed.await {
            Ok(changed) => {
                at.version = changed.version;
                Ok(Some(changed))
            }
            Err(Error::Moved(_)) => {
                self.sync().await?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// What `step` made before a crash.
    fn done(&self, step: &str) -> Option<&Version> {
        let mut later = self.later.iter();
        later.find(|version| version.metadata.get(STEP) == Some(step))
    }

    /// The next step's name: the same when the decision is run again.
    fn step(&mut self) -> String {
        self.steps += 1;
        format!("{}/{}", self.decision, self.steps)
    }
}

impl Shelf for Space {
    async fn list(&self, path: &str, glob: Option<&str>) -> Result<Vec<(String, Entry)>, Error> {
        self.now.list(path, glob).await
    }

    async fn read(&self, path: &str) -> Result<(Entry, Vec<u8>), Error> {
        self.now.read(path).await
    }

    async fn update<T: Send>(
        &mut self,
        path: &str,
        make: impl Fn(Option<&(Entry, Vec<u8>)>) -> Result<(Vec<u8>, T), Error> + Send + Sync,
    ) -> Result<(Entry, T), Error> {
        if self.now.at.is_none() {
            make(None)?;
            self.make().await?;
        }
        let step = self.step();
        if let Some(done) = self.done(&step).map(|done| done.number) {
            let before = self.now.version(done - 1).find(path).await?;
            let (_, made) = make(before.as_ref())?;
            let (entry, _) = self.now.version(done).read(path).await?;
            return Ok((entry, made));
        }
        loop {
            let there = self.now.find(path).await?;
            let (bytes, made) = make(there.as_ref())?;
            let write = Change::Write {
                path: path.to_owned(),
                bytes,
                mime: None,
                if_version: self.at().map(|at| at.version),
            };
            if let Some(changed) = self.change(write, &step).await? {
                let missing = || Files::NotFound(path.to_owned());
                return Ok((changed.entry.ok_or_else(missing)?, made));
            }
        }
    }
}
