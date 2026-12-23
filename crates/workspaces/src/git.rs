//! The files of a git commit, as `git` has them.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::Error;

/// The metadata an import's version keeps its commit in.
pub const COMMIT: &str = "git.commit";

/// The files of a commit.
#[derive(Default)]
pub struct Commit {
    pub id: String,
    pub files: Vec<(String, Vec<u8>)>,
    /// What was left out, and why.
    pub left_out: Vec<String>,
    /// Whether that is any submodule: one not checked out yet.
    pub partial: bool,
}

/// A line of `git ls-tree`.
struct Listed {
    mode: String,
    id: String,
    path: String,
}

/// The id of commit `at`, or of the one a branch or tag so named is at.
pub fn commit(repo: &Path, at: &str) -> Result<String, Error> {
    let commit = format!("{at}^{{commit}}");
    let id = git(
        repo,
        &["rev-parse", "--verify", "--end-of-options", &commit],
    )?;
    Ok(String::from_utf8_lossy(&id).trim().to_owned())
}

/// The files of commit `at` of the repository `dir`, each at most `max`
/// bytes, and of its submodules that are checked out.
pub fn read(dir: &Path, at: &str, max: u64) -> Result<Commit, Error> {
    let id = commit(dir, at)?;
    let top = git(dir, &["rev-parse", "--show-toplevel"]).ok();
    let top = top.and_then(|top| String::from_utf8(top).ok());
    let mut found = Commit {
        id: id.clone(),
        ..Commit::default()
    };
    let mut repos = vec![(String::new(), id)];
    while let Some((at, commit)) = repos.pop() {
        let root = top.as_deref().map(|top| Path::new(top.trim_end()));
        let repo = match root {
            Some(root) => root.join(&at),
            None => dir.to_owned(),
        };
        let mut blobs = Vec::new();
        for listed in list(&repo, &commit)? {
            let path = format!("{at}{}", listed.path);
            match listed.mode.as_str() {
                "160000" if root.is_some_and(|root| root.join(&path).join(".git").exists()) => {
                    repos.push((format!("{path}/"), listed.id));
                }
                "160000" => {
                    found.left_out.push(format!("{path}: not checked out"));
                    found.partial = true;
                }
                "120000" => found.left_out.push(format!("{path}: a link")),
                _ => blobs.push((path, listed.id)),
            }
        }
        contents(&repo, blobs, max, &mut found)?;
    }
    Ok(found)
}

fn list(repo: &Path, commit: &str) -> Result<Vec<Listed>, Error> {
    let odd = || failed("ls-tree has an odd line");
    let listed = git(repo, &["ls-tree", "-r", "-z", "--full-tree", commit])?;
    let lines = listed.split(|byte| *byte == 0);
    let lines = lines.filter(|line| !line.is_empty()).map(|line| {
        let line = std::str::from_utf8(line).map_err(|_| failed("a path is not UTF-8"))?;
        let (about, path) = line.split_once('\t').ok_or_else(odd)?;
        let mut about = about.split(' ');
        let (mode, _, id) = (about.next(), about.next(), about.next());
        Ok(Listed {
            mode: mode.unwrap_or_default().to_owned(),
            id: id.ok_or_else(odd)?.to_owned(),
            path: path.to_owned(),
        })
    });
    lines.collect()
}

/// Reads `blobs`, paths and ids, into `found`, all from one `git`.
fn contents(
    repo: &Path,
    blobs: Vec<(String, String)>,
    max: u64,
    found: &mut Commit,
) -> Result<(), Error> {
    let mut reading = command(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let mut ask = reading.stdin.take().ok_or_else(|| failed("no input"))?;
    let mut answers = BufReader::new(reading.stdout.take().ok_or_else(|| failed("no output"))?);
    let ids: String = blobs.iter().map(|(_, id)| format!("{id}\n")).collect();
    // Asked from a thread, as git stops reading while its answers wait.
    let asking = std::thread::spawn(move || ask.write_all(ids.as_bytes()));
    for (path, id) in blobs {
        let mut about = String::new();
        answers.read_line(&mut about).map_err(failed)?;
        let size = about.trim_end().rsplit(' ').next().unwrap_or_default();
        let Ok(size) = size.parse::<u64>() else {
            return Err(failed(format!("no {path}, blob {id}")));
        };
        if size > max {
            let mut skipped = answers.by_ref().take(size + 1);
            std::io::copy(&mut skipped, &mut std::io::sink()).map_err(failed)?;
            found.left_out.push(format!("{path}: {size} bytes"));
            continue;
        }
        let mut bytes = vec![0; size as usize + 1];
        answers.read_exact(&mut bytes).map_err(failed)?;
        bytes.pop();
        found.files.push((path, bytes));
    }
    let asked = asking.join().map_err(|_| failed("it was not asked"))?;
    asked.map_err(failed)?;
    match reading.wait().map_err(failed)?.success() {
        true => Ok(()),
        false => Err(failed("cat-file failed")),
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    let done = command(repo).args(args).output().map_err(failed)?;
    match done.status.success() {
        true => Ok(done.stdout),
        false => Err(failed(String::from_utf8_lossy(&done.stderr).trim())),
    }
}

/// `git` on `repo`, whoever owns it, as its caller named it. It reads only
/// what is there, so it runs nothing the repository's settings name to
/// fetch the rest.
fn command(repo: &Path) -> Command {
    let whole = repo.canonicalize().unwrap_or_else(|_| PathBuf::from(repo));
    let mut git = Command::new("git");
    git.arg("-c")
        .arg(format!("safe.directory={}", whole.display()))
        .arg("-C")
        .arg(whole)
        .env("GIT_NO_LAZY_FETCH", "1");
    git
}

fn failed(why: impl std::fmt::Display) -> Error {
    Error::Git(why.to_string())
}
