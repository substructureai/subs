use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::json;
use substructure::Time;
use substructure_files::{Corpus, Entry, Error as Files, Found, Grep, clean, glob, search};
use substructure_host::{Owner, Run};
use substructure_workspaces::{
    Caller, Can, Change, Changed, Connect, Error, Metadata, Reach, Version, Workspaces,
};

use crate::Catalog;
use crate::error::say;
use crate::files::Shelf;
use crate::mount::{Mounts, owner};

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

const READ_ONLY: Error = Error::Refused("a mounted folder's files can't be changed");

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
    mounts: Mounts,
}

/// A workspace as it was at a version, or with none, no files; and beside
/// them, read only, the mounts' folders.
#[derive(Clone)]
pub struct Snapshot {
    all: Workspaces,
    agent: Caller,
    at: Option<At>,
    mounts: Arc<Vec<Folder>>,
}

/// A mounted folder.
struct Folder {
    name: String,
    /// Its files, or why they can't be read.
    files: Result<Snapshot, String>,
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
    pub fn new(all: Workspaces, catalog: Arc<dyn Catalog>) -> Self {
        Self {
            mounts: Mounts::new(all.clone(), catalog),
            all,
            agents: Arc::default(),
        }
    }

    pub fn mounts(&self) -> &Mounts {
        &self.mounts
    }

    /// The files at `at` for the decision `run` asks for, as they are now:
    /// see [`Space::sync`]; with the folders of `mounts`.
    pub async fn open(
        &self,
        run: &Run,
        at: Option<At>,
        mounts: &[String],
    ) -> Result<Space, String> {
        let mut folders = Vec::new();
        for name in mounts {
            folders.push(Folder {
                name: name.clone(),
                files: self.folder(&run.owner.tenant, name).await,
            });
        }
        let agent = self.agent(person(&run.owner), Can::Manage).await;
        let mut space = Space {
            now: Snapshot {
                all: self.all.clone(),
                agent: agent.map_err(say)?,
                at,
                mounts: Arc::new(folders),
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

    /// The files of `tenant`'s mount `name`.
    async fn folder(&self, tenant: &str, name: &str) -> Result<Snapshot, String> {
        let at = self.mounts.at(tenant, name).await?;
        let agent = self.agent(owner(tenant), Can::Read).await;
        Ok(Snapshot {
            all: self.all.clone(),
            agent: agent.map_err(say)?,
            at: Some(at),
            mounts: Arc::default(),
        })
    }

    /// An agent that `can` do what the person named `name` can.
    async fn agent(&self, name: String, can: Can) -> Result<Caller, Error> {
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
            can,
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
    /// The version it is at: 0 for none.
    pub fn version(&self) -> u64 {
        self.at.as_ref().map_or(0, |at| at.version)
    }

    /// The mount `path` is in, and the path in it.
    fn folder(&self, path: &str) -> Result<Option<(&Folder, String)>, Error> {
        let path = clean(path)?;
        let (first, rest) = path.split_once('/').unwrap_or((&path, ""));
        let found = self.mounts.iter().find(|folder| folder.name == first);
        Ok(found.map(|folder| (folder, rest.to_owned())))
    }

    /// Whether `path` is in a mount.
    pub fn is_read_only(&self, path: &str) -> bool {
        matches!(self.folder(path), Ok(Some(_)))
    }

    /// Refused if `path` is in a mount.
    pub fn check_changes(&self, path: &str) -> Result<(), Error> {
        match self.is_read_only(path) {
            true => Err(READ_ONLY),
            false => Ok(()),
        }
    }

    pub async fn list(
        &self,
        path: &str,
        glob: Option<&str>,
        version: Option<u64>,
    ) -> Result<Vec<(String, Entry)>, Error> {
        if let Some((folder, rest)) = self.folder(path)? {
            let listed = folder.files()?.kept(&rest, glob, version).await;
            return listed.map_err(|error| folder.at(error));
        }
        let mut listed = self.kept(path, glob, version).await?;
        if self.mounts.is_empty() || version.is_some() || !clean(path)?.is_empty() {
            return Ok(listed);
        }
        listed.retain(|(name, _)| !self.is_read_only(name));
        for folder in self.mounts.iter() {
            let name = &folder.name;
            let Some(pattern) = glob else {
                listed.push((name.clone(), Entry::dir(name, String::new())));
                continue;
            };
            let matches = self::glob(pattern)?;
            let all = folder.files()?.kept("", Some("**"), None).await?;
            let all = all.into_iter();
            let all = all.map(|(path, entry)| (format!("{name}/{path}"), entry));
            listed.extend(all.filter(|(path, _)| matches(path)));
        }
        listed.sort_by(|(one, _), (other, _)| one.cmp(other));
        Ok(listed)
    }

    /// [`Snapshot::list`], but for mounts.
    async fn kept(
        &self,
        path: &str,
        glob: Option<&str>,
        version: Option<u64>,
    ) -> Result<Vec<(String, Entry)>, Error> {
        match &self.at {
            Some(at) => {
                let version = Some(before(at, version)?);
                let listed = self.all.files_in(&self.agent, &at.id, path, glob, version);
                listed.await
            }
            None if substructure_files::clean(path)?.is_empty() => Ok(Vec::new()),
            None => Err(Files::NotFound(path.to_owned()).into()),
        }
    }

    pub async fn read(&self, path: &str, version: Option<u64>) -> Result<(Entry, Vec<u8>), Error> {
        if let Some((folder, rest)) = self.folder(path)? {
            if rest.is_empty() {
                return Err(Files::IsDir(folder.name.clone()).into());
            }
            let read = Box::pin(folder.files()?.read(&rest, version)).await;
            return read.map_err(|error| folder.at(error));
        }
        let Some(at) = &self.at else {
            return Err(Files::NotFound(path.to_owned()).into());
        };
        let version = Some(before(at, version)?);
        let read = self.all.read(&self.agent, &at.id, path, version).await?;
        Ok((read.entry, read.bytes))
    }

    pub async fn grep(&self, grep: Grep, version: Option<u64>) -> Result<Found, Error> {
        let whole = clean(&grep.path)?.is_empty();
        if self.is_read_only(&grep.path) || whole && version.is_none() && !self.mounts.is_empty() {
            return self.search(self.corpus().await?, grep, version).await;
        }
        let Some(at) = &self.at else {
            return Ok(Corpus::default().grep(&grep)?);
        };
        let version = Some(before(at, version)?);
        self.all.grep(&self.agent, &at.id, grep, version).await
    }

    /// [`Snapshot::grep`], with `kept` for its text files, but for
    /// mounts.
    pub async fn search(
        &self,
        kept: Arc<Corpus>,
        grep: Grep,
        version: Option<u64>,
    ) -> Result<Found, Error> {
        let mut parts = Vec::new();
        match self.folder(&grep.path)? {
            Some((folder, _)) => parts.push((folder, folder.files()?.corpus_at(version).await?)),
            None if clean(&grep.path)?.is_empty() => {
                for folder in self.mounts.iter() {
                    parts.push((folder, folder.files()?.corpus_at(None).await?));
                }
            }
            None => {}
        }
        let parts = parts.into_iter();
        let mut parts: Vec<_> = parts
            .map(|(folder, corpus)| (folder.name.clone(), corpus))
            .collect();
        if !self.is_read_only(&grep.path) {
            parts.insert(0, (String::new(), kept));
        }
        let found = tokio::task::spawn_blocking(move || {
            let parts = parts.iter();
            let parts: Vec<_> = parts
                .map(|(dir, corpus)| (dir.as_str(), &**corpus))
                .collect();
            search(&parts, &grep)
        });
        Ok(found
            .await
            .map_err(|error| Error::Stopped(error.to_string()))??)
    }

    /// Its text files, but for mounts'.
    pub async fn corpus(&self) -> Result<Arc<Corpus>, Error> {
        self.corpus_at(None).await
    }

    async fn corpus_at(&self, version: Option<u64>) -> Result<Arc<Corpus>, Error> {
        match &self.at {
            Some(at) => {
                let version = Some(before(at, version)?);
                self.all.corpus(&self.agent, &at.id, version).await
            }
            None => Ok(Arc::default()),
        }
    }

    /// The versions up to its own that changed `path`, latest first, at
    /// most `most`.
    pub async fn history(&self, path: &str, most: usize) -> Result<Vec<Version>, Error> {
        if let Some((folder, rest)) = self.folder(path)? {
            let history = Box::pin(folder.files()?.history(&rest, most)).await;
            return history.map_err(|error| folder.at(error));
        }
        let Some(at) = &self.at else {
            return Ok(Vec::new());
        };
        let version = Some(at.version);
        let history = self.all.history(&self.agent, &at.id, path, version, most);
        history.await
    }

    /// The file at `path`, if there is one.
    pub async fn find(
        &self,
        path: &str,
        version: Option<u64>,
    ) -> Result<Option<(Entry, Vec<u8>)>, Error> {
        match self.read(path, version).await {
            Ok(found) => Ok(Some(found)),
            Err(Error::Files(Files::NotFound(_))) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl Folder {
    fn files(&self) -> Result<&Snapshot, Error> {
        let files = self.files.as_ref();
        files.map_err(|why| Error::Stopped(format!("{}/ can't be read now: {why}", self.name)))
    }

    /// `error`, on a path in it, as on that path from the top.
    fn at(&self, error: Error) -> Error {
        let at = |path: String| format!("{}/{path}", self.name);
        match error {
            Error::Files(Files::NotFound(path)) => Files::NotFound(at(path)).into(),
            Error::Files(Files::IsDir(path)) => Files::IsDir(at(path)).into(),
            Error::Files(Files::NotDir(path)) => Files::NotDir(at(path)).into(),
            error => error,
        }
    }
}

/// `version` of the workspace, if it is not after `at`, or else `at`'s.
fn before(at: &At, version: Option<u64>) -> Result<u64, Error> {
    match version {
        Some(version) if version > at.version => Err(Error::NoVersion(version)),
        version => Ok(version.unwrap_or(at.version)),
    }
}

impl Space {
    /// The workspace, and its version now.
    pub fn at(&self) -> Option<&At> {
        self.now.at.as_ref()
    }

    /// Every file, but for those of mounts.
    pub async fn kept(&self) -> Result<Vec<(String, Entry)>, Error> {
        self.now.kept("", Some("**"), None).await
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
        let add = Change::Add {
            dir: dir.to_owned(),
            name: name.to_owned(),
            bytes,
            mime: Some(mime.to_owned()),
        };
        Ok(self.apply(add).await?.0)
    }

    /// Writes file `path`, in place of any there.
    pub async fn write(
        &mut self,
        path: &str,
        bytes: Vec<u8>,
        mime: Option<String>,
    ) -> Result<(), Error> {
        self.put(path, mime, |_| Ok((bytes.clone(), ()))).await?;
        Ok(())
    }

    /// Makes `change` to the latest version. The path it changed, and the
    /// version it made.
    async fn apply(&mut self, change: Change) -> Result<(String, u64), Error> {
        let step = self.step();
        if let Some(done) = self.done(&step) {
            return Ok((done.path.clone(), done.number));
        }
        loop {
            if let Some(changed) = self.change(change.clone(), &step).await? {
                return Ok((changed.path, changed.version));
            }
        }
    }

    /// [`Shelf::update`], where the file's type is `mime`, or its own.
    async fn put<T: Send>(
        &mut self,
        path: &str,
        mime: Option<String>,
        make: impl Fn(Option<&(Entry, Vec<u8>)>) -> Result<(Vec<u8>, T), Error> + Send + Sync,
    ) -> Result<(Entry, T), Error> {
        self.now.check_changes(path)?;
        if self.now.at.is_none() {
            make(None)?;
            self.make().await?;
        }
        let step = self.step();
        if let Some(done) = self.done(&step).map(|done| done.number) {
            let before = self.now.find(path, Some(done - 1)).await?;
            let (_, made) = make(before.as_ref())?;
            let (entry, _) = self.now.read(path, Some(done)).await?;
            return Ok((entry, made));
        }
        loop {
            let there = self.now.find(path, None).await?;
            let (bytes, made) = make(there.as_ref())?;
            let write = Change::Write {
                path: path.to_owned(),
                bytes,
                mime: mime.clone(),
                if_version: self.at().map(|at| at.version),
            };
            if let Some(changed) = self.change(write, &step).await? {
                let missing = || Files::NotFound(path.to_owned());
                return Ok((changed.entry.ok_or_else(missing)?, made));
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
    /// before a crash, at the version it started at.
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
            version: from.map_or(0, |at| at.version),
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
    async fn list(
        &self,
        path: &str,
        glob: Option<&str>,
        version: Option<u64>,
    ) -> Result<Vec<(String, Entry)>, Error> {
        self.now.list(path, glob, version).await
    }

    async fn read(&self, path: &str, version: Option<u64>) -> Result<(Entry, Vec<u8>), Error> {
        self.now.read(path, version).await
    }

    async fn grep(&self, grep: Grep, version: Option<u64>) -> Result<Found, Error> {
        self.now.grep(grep, version).await
    }

    async fn history(&self, path: &str, most: usize) -> Result<Vec<Version>, Error> {
        self.now.history(path, most).await
    }

    async fn update<T: Send>(
        &mut self,
        path: &str,
        make: impl Fn(Option<&(Entry, Vec<u8>)>) -> Result<(Vec<u8>, T), Error> + Send + Sync,
    ) -> Result<(Entry, T), Error> {
        self.put(path, None, make).await
    }

    async fn copy(&mut self, from: &str, version: Option<u64>, to: &str) -> Result<(), Error> {
        self.now.check_changes(to)?;
        if self.now.is_read_only(from) {
            let (entry, bytes) = self.now.read(from, version).await?;
            return self.write(to, bytes, entry.mime).await;
        }
        let Some(at) = self.at() else {
            return Err(Files::NotFound(from.to_owned()).into());
        };
        let copy = Change::Copy {
            version: version
                .map(|version| before(at, Some(version)))
                .transpose()?,
            from: from.to_owned(),
            to: to.to_owned(),
        };
        self.apply(copy).await.map(drop)
    }

    async fn delete(&mut self, path: &str) -> Result<Option<u64>, Error> {
        self.now.check_changes(path)?;
        if self.at().is_none() {
            return Err(Files::NotFound(path.to_owned()).into());
        }
        let path = path.to_owned();
        let (_, made) = self.apply(Change::Delete { path }).await?;
        Ok(Some(made - 1))
    }
}
