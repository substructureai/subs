use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use globset::GlobBuilder;

use crate::{Entry, Error, Kind, Store, hash};

/// A tree's operations on a store. Paths are `/`-separated names under
/// the root; a leading `/` and `.` are ignored, and `..` is refused.
pub struct Files<S> {
    store: S,
}

impl<S: Store> Files<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// The entries of directory blob `dir`.
    pub async fn entries(&self, dir: Option<&str>) -> Result<Vec<Entry>, Error> {
        let Some(dir) = dir else {
            return Ok(Vec::new());
        };
        entries(dir, &self.bytes(dir).await?)
    }

    /// The entry at `path`, if there is one. The root has none.
    pub async fn find(&self, root: Option<&str>, path: &str) -> Result<Option<Entry>, Error> {
        let names = names(path)?;
        let Some((last, dirs)) = names.split_last() else {
            return Err(Error::BadPath(path.to_owned()));
        };
        let mut dir = root.map(str::to_owned);
        for (depth, name) in dirs.iter().enumerate() {
            let entries = self.entries(dir.as_deref()).await?;
            dir = match named(&entries, name) {
                Some(entry) if entry.kind == Kind::Dir => Some(entry.hash.clone()),
                Some(_) => return Err(Error::NotDir(names[..=depth].join("/"))),
                None => return Ok(None),
            };
        }
        let entries = self.entries(dir.as_deref()).await?;
        Ok(named(&entries, last).cloned())
    }

    /// The entries of directory `path`, `""` for the root.
    pub async fn list(&self, root: Option<&str>, path: &str) -> Result<Vec<Entry>, Error> {
        let dir = self.dir(root, path).await?;
        self.entries(dir.as_deref()).await
    }

    /// Each file under directory `path` whose path below it matches
    /// `glob`, by that path, in order. `*` matches within a name and `**`
    /// across them.
    pub async fn glob(
        &self,
        root: Option<&str>,
        path: &str,
        glob: &str,
    ) -> Result<Vec<(String, Entry)>, Error> {
        let matches = self::glob(glob)?;
        let mut found = Vec::new();
        let mut dirs = vec![(String::new(), self.dir(root, path).await?)];
        while let Some((at, dir)) = dirs.pop() {
            for entry in self.entries(dir.as_deref()).await? {
                let below = match at.is_empty() {
                    true => entry.name.clone(),
                    false => format!("{at}/{}", entry.name),
                };
                match entry.kind {
                    Kind::Dir => dirs.push((below, Some(entry.hash))),
                    Kind::File if matches(&below) => found.push((below, entry)),
                    Kind::File => {}
                }
            }
        }
        found.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(found)
    }

    /// File `path`, and its bytes.
    pub async fn read(&self, root: Option<&str>, path: &str) -> Result<(Entry, Vec<u8>), Error> {
        let entry = self.find(root, path).await?;
        let entry = entry.ok_or_else(|| Error::NotFound(path.to_owned()))?;
        if entry.kind == Kind::Dir {
            return Err(Error::IsDir(path.to_owned()));
        }
        let bytes = self.bytes(&entry.hash).await?;
        Ok((entry, bytes))
    }

    /// The root with `bytes` as file `path`, and its entry. Directories it
    /// is in are made.
    pub async fn write(
        &self,
        root: Option<&str>,
        path: &str,
        bytes: Vec<u8>,
        mime: Option<String>,
    ) -> Result<(String, Entry), Error> {
        let entry = Entry::file("", &bytes, mime);
        self.store.put(bytes).await?;
        let root = self.set(root, path, entry.clone()).await?;
        let name = names(path)?.last().map(|name| name.to_string());
        Ok((
            root,
            Entry {
                name: name.unwrap_or_default(),
                ..entry
            },
        ))
    }

    /// The root of a tree of just `files`, paths and bytes; none if there
    /// are none.
    pub async fn build(&self, files: Vec<(String, Vec<u8>)>) -> Result<Option<String>, Error> {
        let mut dirs: BTreeMap<Vec<String>, BTreeMap<String, Entry>> = BTreeMap::new();
        let mut blobs = Vec::with_capacity(files.len());
        for (path, bytes) in files {
            let mut at: Vec<String> = names(&path)?.into_iter().map(str::to_owned).collect();
            let name = at.pop().ok_or(Error::BadPath(path))?;
            let entry = Entry::file(&name, &bytes, None);
            dirs.entry(at).or_default().insert(name, entry);
            blobs.push(bytes);
        }
        let mut root = None;
        // The last is never above another, so each is whole when its turn comes.
        while let Some((mut at, entries)) = dirs.pop_last() {
            let bytes = dir_bytes(entries.values())?;
            let digest = hash(&bytes);
            blobs.push(bytes);
            let Some(name) = at.pop() else {
                root = Some(digest);
                break;
            };
            let dir = Entry::dir(&name, digest);
            let path = at.iter().chain([&name]).cloned().collect::<Vec<_>>();
            if dirs.entry(at).or_default().insert(name, dir).is_some() {
                return Err(Error::NotDir(path.join("/")));
            }
        }
        self.store.put_all(blobs).await?;
        Ok(root)
    }

    /// Stores what `entry` is, and all that is in it, in `other` too.
    pub async fn give<T: Store>(&self, entry: &Entry, other: &Files<T>) -> Result<(), Error> {
        let mut left = vec![entry.clone()];
        while let Some(entry) = left.pop() {
            let bytes = self.bytes(&entry.hash).await?;
            if entry.kind == Kind::Dir {
                left.extend(entries(&entry.hash, &bytes)?);
            }
            other.store.put(bytes).await?;
        }
        Ok(())
    }

    /// Each file below the top that `from` and `to` do not both have the
    /// same, by path, in order: what it is in each.
    pub async fn changed(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Vec<Difference>, Error> {
        let mut found = Vec::new();
        let owned = |root: Option<&str>| root.map(str::to_owned);
        let mut dirs = vec![(String::new(), owned(from), owned(to))];
        while let Some((at, from, to)) = dirs.pop() {
            if from == to {
                continue;
            }
            let mut both: BTreeMap<String, (Option<Entry>, Option<Entry>)> = BTreeMap::new();
            for entry in self.entries(from.as_deref()).await? {
                let name = entry.name.clone();
                both.entry(name).or_default().0 = Some(entry);
            }
            for entry in self.entries(to.as_deref()).await? {
                let name = entry.name.clone();
                both.entry(name).or_default().1 = Some(entry);
            }
            for (name, (from, to)) in both {
                let path = join(&at, &name);
                let (from, from_dir) = parted(from);
                let (to, to_dir) = parted(to);
                dirs.push((path.clone(), from_dir, to_dir));
                if from != to {
                    found.push(Difference { path, from, to });
                }
            }
        }
        found.sort_by(|one, other| one.path.cmp(&other.path));
        Ok(found)
    }

    /// The root with `entry`, renamed, at `path`, in place of what was
    /// there. Directories it is in are made. Refused if a directory is
    /// there and `entry` is a file.
    pub async fn set(&self, root: Option<&str>, path: &str, entry: Entry) -> Result<String, Error> {
        let names = names(path)?;
        let Some((last, dirs)) = names.split_last() else {
            return Err(Error::BadPath(path.to_owned()));
        };
        let mut levels = Vec::with_capacity(names.len());
        let mut dir = root.map(str::to_owned);
        for (depth, name) in dirs.iter().enumerate() {
            let entries = self.entries(dir.as_deref()).await?;
            dir = match named(&entries, name) {
                Some(entry) if entry.kind == Kind::Dir => Some(entry.hash.clone()),
                Some(_) => return Err(Error::NotDir(names[..=depth].join("/"))),
                None => None,
            };
            levels.push(entries);
        }
        let entries = self.entries(dir.as_deref()).await?;
        if entry.kind == Kind::File
            && named(&entries, last).is_some_and(|there| there.kind == Kind::Dir)
        {
            return Err(Error::IsDir(names.join("/")));
        }
        levels.push(entries);
        let mut child = Entry {
            name: last.to_string(),
            ..entry
        };
        for depth in (0..levels.len()).rev() {
            let mut entries = std::mem::take(&mut levels[depth]);
            match entries.binary_search_by(|entry| entry.name.as_str().cmp(&child.name)) {
                Ok(at) => entries[at] = child,
                Err(at) => entries.insert(at, child),
            }
            let hash = self.put_dir(&entries).await?;
            match depth.checked_sub(1) {
                Some(up) => child = Entry::dir(names[up], hash),
                None => return Ok(hash),
            }
        }
        Err(Error::BadPath(path.to_owned()))
    }

    /// The root without the file or directory at `path`, or any directory
    /// that leaves empty; none if nothing is left.
    pub async fn remove(&self, root: Option<&str>, path: &str) -> Result<Option<String>, Error> {
        let names = names(path)?;
        if names.is_empty() {
            return Err(Error::BadPath(path.to_owned()));
        }
        let mut levels = Vec::with_capacity(names.len());
        let mut dir = root.map(str::to_owned);
        for (depth, name) in names.iter().enumerate() {
            let entries = self.entries(dir.as_deref()).await?;
            let at = entries.binary_search_by(|entry| entry.name.as_str().cmp(name));
            let at = at.map_err(|_| Error::NotFound(names.join("/")))?;
            if depth + 1 < names.len() && entries[at].kind != Kind::Dir {
                return Err(Error::NotDir(names[..=depth].join("/")));
            }
            dir = Some(entries[at].hash.clone());
            levels.push((entries, at));
        }
        let mut child = None;
        for (depth, (mut entries, at)) in levels.into_iter().enumerate().rev() {
            match child.take() {
                Some(entry) => entries[at] = entry,
                None => _ = entries.remove(at),
            }
            if entries.is_empty() {
                continue;
            }
            let hash = self.put_dir(&entries).await?;
            match depth.checked_sub(1) {
                Some(up) => child = Some(Entry::dir(names[up], hash)),
                None => return Ok(Some(hash)),
            }
        }
        Ok(None)
    }

    /// The hash of directory `path`, none if it is empty.
    async fn dir(&self, root: Option<&str>, path: &str) -> Result<Option<String>, Error> {
        if names(path)?.is_empty() {
            return Ok(root.map(str::to_owned));
        }
        match self.find(root, path).await? {
            Some(entry) if entry.kind == Kind::Dir => Ok(Some(entry.hash)),
            Some(_) => Err(Error::NotDir(path.to_owned())),
            None => Err(Error::NotFound(path.to_owned())),
        }
    }

    async fn put_dir(&self, entries: &[Entry]) -> Result<String, Error> {
        let bytes = dir_bytes(entries)?;
        let digest = hash(&bytes);
        self.store.put(bytes).await?;
        Ok(digest)
    }

    pub async fn bytes(&self, hash: &str) -> Result<Vec<u8>, Error> {
        let bytes = self.store.get(hash).await?;
        bytes.ok_or_else(|| Error::Missing(hash.to_owned()))
    }
}

/// A file that differs between two trees: what it is in each, if there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub path: String,
    pub from: Option<Entry>,
    pub to: Option<Entry>,
}

/// The file `entry` is, and the hash of the directory it is.
fn parted(entry: Option<Entry>) -> (Option<Entry>, Option<String>) {
    match entry {
        Some(entry) if entry.kind == Kind::Dir => (None, Some(entry.hash)),
        entry => (entry, None),
    }
}

/// Whether a path matches `glob`, as [`Files::glob`] has it.
pub fn glob(glob: &str) -> Result<impl Fn(&str) -> bool + use<>, Error> {
    let bad = |error: globset::Error| Error::BadGlob(glob.to_owned(), error.kind().to_string());
    let glob = GlobBuilder::new(glob).literal_separator(true).build();
    let matcher = glob.map_err(bad)?.compile_matcher();
    Ok(move |path: &str| matcher.is_match(path))
}

/// `path` as the tree reads it: its names joined by `/`, `""` for the
/// root. Refused if one is `..`.
pub fn clean(path: &str) -> Result<String, Error> {
    Ok(names(path)?.join("/"))
}

/// `path`'s names. Refused if one is `..`.
fn names(path: &str) -> Result<Vec<&str>, Error> {
    let names = path
        .split('/')
        .filter(|name| !name.is_empty() && *name != ".");
    let names: Vec<&str> = names.collect();
    match names
        .iter()
        .any(|name| *name == ".." || name.contains('\0'))
    {
        true => Err(Error::BadPath(path.to_owned())),
        false => Ok(names),
    }
}

fn named<'a>(entries: &'a [Entry], name: &str) -> Option<&'a Entry> {
    let at = entries.binary_search_by(|entry| entry.name.as_str().cmp(name));
    at.ok().map(|at| &entries[at])
}

fn join(dir: &str, name: &str) -> String {
    match dir.trim_matches('/') {
        "" => name.to_owned(),
        dir => format!("{dir}/{name}"),
    }
}

/// A store in memory.
#[derive(Default)]
pub struct Memory(Mutex<HashMap<String, Vec<u8>>>);

#[async_trait]
impl Store for Memory {
    async fn get(&self, hash: &str) -> Result<Option<Vec<u8>>, Error> {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(kept.get(hash).cloned())
    }

    async fn put(&self, bytes: Vec<u8>) -> Result<(), Error> {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.insert(hash(&bytes), bytes);
        Ok(())
    }
}

/// The directory blob of `entries`, which are in order.
fn dir_bytes<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    for entry in entries {
        let line = serde_json::to_string(entry).map_err(|error| Error::Store(error.to_string()));
        bytes.extend(line?.into_bytes());
        bytes.push(b'\n');
    }
    Ok(bytes)
}

/// The entries of directory blob `dir`, whose bytes are `bytes`.
pub fn entries(dir: &str, bytes: &[u8]) -> Result<Vec<Entry>, Error> {
    let corrupt = |why: String| Error::Corrupt(dir.to_owned(), why);
    let text = std::str::from_utf8(bytes).map_err(|error| corrupt(error.to_string()))?;
    let lines = text.lines().map(serde_json::from_str);
    let entries: Result<Vec<Entry>, _> = lines.collect();
    entries.map_err(|error| corrupt(error.to_string()))
}
