use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::{OptionalExtension, Transaction};
use substructure_files::{Corpus, Doc, Error as Files, Found, Grep, Kind, as_text, entries};

use crate::access::{access, acting};
use crate::workspace::{Tree, tree};
use crate::{Caller, Can, Error, Workspaces};

/// The most bytes of text kept in memory, past the last tree searched.
const KEPT: usize = 128 << 20;

/// The trees searched last, the latest at the end. A tree never changes,
/// so what is kept is never stale.
#[derive(Clone, Default)]
pub struct Cache(Arc<Mutex<Vec<Kept>>>);

#[derive(Clone)]
struct Kept {
    owner: String,
    root: String,
    corpus: Arc<Corpus>,
}

impl Workspaces {
    /// Searches the text files of `workspace`, as it was at `version`, or
    /// is.
    pub async fn grep(
        &self,
        caller: &Caller,
        workspace: &str,
        grep: Grep,
        version: Option<u64>,
    ) -> Result<Found, Error> {
        let corpus = self.texts(caller, workspace, &grep.path, version).await?;
        let search = tokio::task::spawn_blocking(move || corpus.grep(&grep));
        let found = search.await;
        Ok(found.map_err(|error| Error::Stopped(error.to_string()))??)
    }

    /// The text files of all of `workspace`.
    pub async fn corpus(
        &self,
        caller: &Caller,
        workspace: &str,
        version: Option<u64>,
    ) -> Result<Arc<Corpus>, Error> {
        self.texts(caller, workspace, "", version).await
    }

    /// The text files of all of `workspace`, for one who can read `path`.
    async fn texts(
        &self,
        caller: &Caller,
        workspace: &str,
        path: &str,
        version: Option<u64>,
    ) -> Result<Arc<Corpus>, Error> {
        let (by, of, at) = (caller.clone(), workspace.to_owned(), path.to_owned());
        let open = move |db: &Transaction| {
            let access = access(db, &acting(db, &by)?, &of, &at, Can::Read)?;
            tree(db, &access.owner, &of, version)
        };
        let Tree { owner, root, .. } = self.db.run(open).await?;
        let Some(root) = root else {
            return Ok(Arc::default());
        };
        if let Some(corpus) = self.cache.get(&owner, &root) {
            return Ok(corpus);
        }
        let known = self.cache.texts(&owner);
        let (of, from) = (owner.clone(), root.clone());
        let corpus = self.db.run(move |db| load(db, &of, from, &known)).await?;
        let corpus = Arc::new(corpus);
        self.cache.keep(Kept {
            owner,
            root,
            corpus: corpus.clone(),
        });
        Ok(corpus)
    }
}

impl Cache {
    fn get(&self, owner: &str, root: &str) -> Option<Arc<Corpus>> {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let is = |kept: &Kept| kept.owner == owner && kept.root == root;
        let at = kept.iter().position(is)?;
        let found = kept.remove(at);
        let corpus = found.corpus.clone();
        kept.push(found);
        Some(corpus)
    }

    /// Each text of `owner`'s in memory, by its hash: most of a new
    /// version's are in the one before.
    fn texts(&self, owner: &str) -> HashMap<String, Arc<str>> {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let theirs = kept.iter().filter(|kept| kept.owner == owner);
        let docs = theirs.flat_map(|kept| kept.corpus.docs());
        docs.map(|doc| (doc.entry.hash.clone(), doc.text.clone()))
            .collect()
    }

    fn keep(&self, new: Kept) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.retain(|kept| kept.owner != new.owner || kept.root != new.root);
        kept.push(new);
        let mut size = 0;
        let sizes = kept.iter().rev().map(|kept| kept.corpus.size());
        let fit = sizes.take_while(|corpus| {
            size += corpus;
            size <= KEPT
        });
        let first = kept.len() - fit.count().max(1);
        kept.drain(..first);
    }
}

/// The text files of `owner`'s tree `root`, but for those `known`, read in
/// one transaction.
fn load(
    db: &Transaction,
    owner: &str,
    root: String,
    known: &HashMap<String, Arc<str>>,
) -> Result<Corpus, Error> {
    let mut query = db.prepare("SELECT bytes FROM blobs WHERE owner = ?1 AND hash = ?2")?;
    let mut blob = |hash: &str| -> Result<Vec<u8>, Error> {
        let found = query
            .query_row([owner, hash], |row| row.get(0))
            .optional()?;
        found.ok_or_else(|| Files::Missing(hash.to_owned()).into())
    };
    let mut docs = Vec::new();
    let mut dirs = vec![(String::new(), root)];
    while let Some((at, dir)) = dirs.pop() {
        for entry in entries(&dir, &blob(&dir)?)? {
            let path = format!("{at}{}", entry.name);
            if entry.kind == Kind::Dir {
                dirs.push((format!("{path}/"), entry.hash));
                continue;
            }
            if !entry.is_text() {
                continue;
            }
            let text = match known.get(&entry.hash) {
                Some(text) => text.clone(),
                None => match as_text(&blob(&entry.hash)?) {
                    Some(text) => text.into(),
                    None => continue,
                },
            };
            docs.push(Doc { path, entry, text });
        }
    }
    Ok(Corpus::new(docs))
}
