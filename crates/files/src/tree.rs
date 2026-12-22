use std::collections::HashMap;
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
        let bytes = self.bytes(dir).await?;
        let corrupt = |why: String| Error::Corrupt(dir.to_owned(), why);
        let text = std::str::from_utf8(&bytes).map_err(|error| corrupt(error.to_string()))?;
        let lines = text.lines().map(serde_json::from_str);
        let entries: Result<Vec<Entry>, _> = lines.collect();
        entries.map_err(|error| corrupt(error.to_string()))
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
        let bad = |error: globset::Error| Error::BadGlob(glob.to_owned(), error.kind().to_string());
        let glob = GlobBuilder::new(glob).literal_separator(true).build();
        let matcher = glob.map_err(bad)?.compile_matcher();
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
                    Kind::File if matcher.is_match(&below) => found.push((below, entry)),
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

    /// The root with `bytes` added to directory `dir` as file `name`, or
    /// if another file has that name, `name-2` and so on before its
    /// extension; and its path. A file of the same bytes and name is
    /// kept, not added again.
    pub async fn add(
        &self,
        root: Option<&str>,
        dir: &str,
        name: &str,
        bytes: Vec<u8>,
        mime: Option<String>,
    ) -> Result<(String, String), Error> {
        if names(name)?.len() != 1 {
            return Err(Error::BadPath(name.to_owned()));
        }
        let there = match self.dir(root, dir).await {
            Err(Error::NotFound(_)) => None,
            found => found?,
        };
        let entries = self.entries(there.as_deref()).await?;
        let digest = hash(&bytes);
        let (stem, extension) = match name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
            _ => (name, String::new()),
        };
        let mut n = 1;
        let free = loop {
            let tried = match n {
                1 => name.to_owned(),
                n => format!("{stem}-{n}{extension}"),
            };
            match named(&entries, &tried) {
                Some(entry) if entry.kind == Kind::File && entry.hash == digest => {
                    let root = root.ok_or_else(|| Error::NotFound(dir.to_owned()))?;
                    return Ok((root.to_owned(), join(dir, &tried)));
                }
                Some(_) => n += 1,
                None => break tried,
            }
        };
        let path = join(dir, &free);
        let (root, _) = self.write(root, &path, bytes, mime).await?;
        Ok((root, path))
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
        let mut bytes = Vec::new();
        for entry in entries {
            let line =
                serde_json::to_string(entry).map_err(|error| Error::Store(error.to_string()));
            bytes.extend(line?.into_bytes());
            bytes.push(b'\n');
        }
        let digest = hash(&bytes);
        self.store.put(bytes).await?;
        Ok(digest)
    }

    async fn bytes(&self, hash: &str) -> Result<Vec<u8>, Error> {
        let bytes = self.store.get(hash).await?;
        bytes.ok_or_else(|| Error::Missing(hash.to_owned()))
    }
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

/// A store that keeps what is put in memory, over another it reads
/// through to, until [`Buffer::flush`].
pub struct Buffer<S> {
    inner: S,
    kept: Mutex<HashMap<String, Vec<u8>>>,
}

impl<S: Store> Buffer<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            kept: Mutex::default(),
        }
    }

    /// Puts what it keeps in the store under it.
    pub async fn flush(&self) -> Result<(), Error> {
        let kept = {
            let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *kept)
        };
        for bytes in kept.into_values() {
            self.inner.put(bytes).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl<S: Store> Store for Buffer<S> {
    async fn get(&self, hash: &str) -> Result<Option<Vec<u8>>, Error> {
        let kept = {
            let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
            kept.get(hash).cloned()
        };
        match kept {
            Some(bytes) => Ok(Some(bytes)),
            None => self.inner.get(hash).await,
        }
    }

    async fn put(&self, bytes: Vec<u8>) -> Result<(), Error> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.insert(hash(&bytes), bytes);
        Ok(())
    }
}
