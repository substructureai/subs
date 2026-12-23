use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::Value;
use substructure_files::{
    Corpus, Doc, Entry, Error as FileError, Files, Found, Grep, Memory, as_text, clean,
};
use substructure_workspaces::{Error, Version};
use tokio::runtime::Handle;
use tokio::sync::Mutex;

use crate::files::{Answer, Outbox, Reads, Shelf, answer, failed};
use crate::space::{Snapshot, Space};

/// Every file below a directory.
const ALL: Option<&str> = Some("**");

/// A script's files: those when its model's answer came, with what it
/// changed over them, held in memory until [`ScriptFiles::save`]. So each
/// run of the script reads what the run before did.
pub struct ScriptFiles {
    shelf: Mutex<Over>,
    outbox: Outbox,
    handle: Handle,
}

/// Changes over a snapshot.
struct Over {
    under: Snapshot,
    /// The files written.
    files: Files<Memory>,
    root: Option<String>,
    /// The files under that were deleted.
    gone: BTreeSet<String>,
}

impl ScriptFiles {
    /// Must be made in a Tokio runtime, and answered off it.
    pub fn new(under: Snapshot, outbox: Outbox) -> Self {
        let shelf = Mutex::new(Over {
            under,
            files: Files::new(Memory::default()),
            root: None,
            gone: BTreeSet::new(),
        });
        Self {
            shelf,
            outbox,
            handle: Handle::current(),
        }
    }

    /// What file tool `name` answers. Blocks.
    pub fn answer(&self, name: &str, arguments: &Value) -> Result<Answer, String> {
        self.handle.block_on(async {
            let mut shelf = self.shelf.lock().await;
            answer(&mut *shelf, &self.outbox, name, arguments, Reads::Script).await
        })
    }

    /// Makes its changes to `space`, which may have moved since the script
    /// started.
    pub async fn save(&self, space: &mut Space) -> Result<(), String> {
        let shelf = self.shelf.lock().await;
        let wrote = shelf.wrote("", ALL).await;
        let wrote = wrote.map_err(|error| error.to_string())?;
        for path in &shelf.gone {
            if wrote.iter().any(|(written, _)| written == path) {
                continue;
            }
            match space.delete(path).await {
                Ok(_) | Err(Error::Files(FileError::NotFound(_))) => {}
                Err(error) => return Err(failed(path, error)),
            }
        }
        for (path, _) in wrote {
            let read = shelf.files.read(shelf.root.as_deref(), &path).await;
            let (entry, bytes) = read.map_err(|error| error.to_string())?;
            let saved = space.write(&path, bytes, entry.mime).await;
            saved.map_err(|error| failed(&path, error))?;
        }
        Ok(())
    }
}

impl Over {
    /// What it wrote in directory `path`.
    async fn wrote(
        &self,
        path: &str,
        glob: Option<&str>,
    ) -> Result<Vec<(String, Entry)>, FileError> {
        let root = self.root.as_deref();
        match glob {
            Some(glob) => self.files.glob(root, path, glob).await,
            None => {
                let entries = self.files.list(root, path).await?.into_iter();
                Ok(entries.map(|entry| (entry.name.clone(), entry)).collect())
            }
        }
    }

    /// Every file below `path`, but for those of mounts.
    async fn own(&self, path: &str, version: Option<u64>) -> Result<Vec<(String, Entry)>, Error> {
        let mut files = self.list(path, ALL, version).await?;
        files.retain(|(name, _)| !self.under.is_read_only(&join(path, name)));
        Ok(files)
    }

    /// What is in directory `path` under, but what was deleted.
    async fn kept(&self, path: &str, glob: Option<&str>) -> Result<Vec<(String, Entry)>, Error> {
        if self.gone.is_empty() {
            return self.under.list(path, glob, None).await;
        }
        let dir = clean(path)?;
        let kept = |name: &str| !self.gone.contains(&join(&dir, name));
        let mut files = self.under.list(path, glob.or(ALL), None).await?;
        files.retain(|(name, _)| kept(name));
        if glob.is_some() {
            return Ok(files);
        }
        if files.is_empty() && !dir.is_empty() {
            return Err(FileError::NotFound(dir).into());
        }
        let entries = files
            .into_iter()
            .map(|(name, entry)| match name.split_once('/') {
                Some((dir, _)) => (dir.to_owned(), Entry::dir(dir, String::new())),
                None => (name, entry),
            });
        let entries: BTreeMap<_, _> = entries.collect();
        Ok(entries.into_iter().collect())
    }

    async fn put(
        &mut self,
        path: &str,
        bytes: Vec<u8>,
        mime: Option<String>,
    ) -> Result<Entry, Error> {
        self.under.check_changes(path)?;
        let written = self.files.write(self.root.as_deref(), path, bytes, mime);
        let (root, entry) = written.await?;
        self.root = Some(root);
        Ok(entry)
    }
}

impl Shelf for Over {
    async fn list(
        &self,
        path: &str,
        glob: Option<&str>,
        version: Option<u64>,
    ) -> Result<Vec<(String, Entry)>, Error> {
        if version.is_some() {
            return self.under.list(path, glob, version).await;
        }
        match (self.kept(path, glob).await, self.wrote(path, glob).await) {
            (Err(Error::Files(FileError::NotFound(_))), wrote) => Ok(wrote?),
            (kept, Err(FileError::NotFound(_))) => kept,
            (kept, wrote) => {
                let all: BTreeMap<_, _> = kept?.into_iter().chain(wrote?).collect();
                Ok(all.into_iter().collect())
            }
        }
    }

    async fn read(&self, path: &str, version: Option<u64>) -> Result<(Entry, Vec<u8>), Error> {
        if version.is_some() {
            return self.under.read(path, version).await;
        }
        match self.files.read(self.root.as_deref(), path).await {
            Err(FileError::NotFound(_)) if self.gone.contains(&clean(path)?) => {
                Err(FileError::NotFound(path.to_owned()).into())
            }
            Err(FileError::NotFound(_)) => self.under.read(path, None).await,
            read => Ok(read?),
        }
    }

    async fn grep(&self, grep: Grep, version: Option<u64>) -> Result<Found, Error> {
        let wrote = self.wrote("", ALL).await?;
        if version.is_some() || wrote.is_empty() && self.gone.is_empty() {
            return self.under.grep(grep, version).await;
        }
        let under = self.under.corpus().await?;
        let mut docs = under.docs().to_vec();
        docs.retain(|doc| {
            !self.gone.contains(&doc.path) && !wrote.iter().any(|(path, _)| *path == doc.path)
        });
        for (path, entry) in wrote {
            let (_, bytes) = self.files.read(self.root.as_deref(), &path).await?;
            if let Some(text) = as_text(&bytes) {
                let text = text.into();
                docs.push(Doc { path, entry, text });
            }
        }
        let kept = Arc::new(Corpus::new(docs));
        self.under.search(kept, grep, None).await
    }

    async fn history(&self, path: &str, most: usize) -> Result<Vec<Version>, Error> {
        self.under.history(path, most).await
    }

    async fn update<T: Send>(
        &mut self,
        path: &str,
        make: impl Fn(Option<&(Entry, Vec<u8>)>) -> Result<(Vec<u8>, T), Error> + Send + Sync,
    ) -> Result<(Entry, T), Error> {
        let there = match self.read(path, None).await {
            Err(Error::Files(FileError::NotFound(_))) => None,
            there => Some(there?),
        };
        let (bytes, made) = make(there.as_ref())?;
        let mime = there.and_then(|(entry, _)| entry.mime);
        Ok((self.put(path, bytes, mime).await?, made))
    }

    async fn copy(&mut self, from: &str, version: Option<u64>, to: &str) -> Result<(), Error> {
        let (from, to) = (clean(from)?, clean(to)?);
        self.under.check_changes(&to)?;
        let mut files = Vec::new();
        match self.read(&from, version).await {
            Ok((entry, bytes)) if !from.is_empty() => files.push((to.clone(), entry.mime, bytes)),
            Err(Error::Files(FileError::IsDir(_) | FileError::BadPath(_)))
                if !self.under.is_read_only(&from) =>
            {
                for (name, _) in self.own(&from, version).await? {
                    let (entry, bytes) = self.read(&join(&from, &name), version).await?;
                    files.push((join(&to, &name), entry.mime, bytes));
                }
            }
            read => _ = read?,
        }
        match self.delete(&to).await {
            Ok(_) | Err(Error::Files(FileError::NotFound(_))) => {}
            Err(error) => return Err(error),
        }
        for (path, mime, bytes) in files {
            self.put(&path, bytes, mime).await?;
        }
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<Option<u64>, Error> {
        let path = clean(path)?;
        self.under.check_changes(&path)?;
        let files = match self.read(&path, None).await {
            Ok(_) => vec![path.clone()],
            Err(Error::Files(FileError::IsDir(_) | FileError::BadPath(_))) => {
                let files = self.own(&path, None).await?.into_iter();
                files.map(|(name, _)| join(&path, &name)).collect()
            }
            Err(error) => return Err(error),
        };
        let kept = self.under.find(&path, None).await;
        let kept = !matches!(kept, Ok(None)) && !self.gone.contains(&path);
        self.gone.extend(files);
        let root = self.root.as_deref();
        let wrote = match path.is_empty() {
            true => Ok(None),
            false => self.files.remove(root, &path).await,
        };
        match wrote {
            Ok(root) => self.root = root,
            Err(FileError::NotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(kept.then(|| self.under.version()))
    }
}

fn join(dir: &str, name: &str) -> String {
    match dir {
        "" => name.to_owned(),
        dir => format!("{dir}/{name}"),
    }
}
