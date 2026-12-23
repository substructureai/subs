use std::path::Path;
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
    let settings = [
        "user.name=t",
        "user.email=t@t",
        "protocol.file.allow=always",
    ];
    let settings = settings.iter().flat_map(|setting| ["-c", setting]);
    let mut git = Command::new("git");
    git.current_dir(dir).args(settings).args(args);
    let done = git.output().unwrap();
    assert!(done.status.success(), "{args:?}: {done:?}");
}

fn commit(dir: &Path) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", "a change"]);
}

fn files(data: &Path, args: &[&str]) -> Output {
    let mut files = Command::new(env!("CARGO_BIN_EXE_files"));
    files.args(args).arg("--data").arg(data).output().unwrap()
}

#[test]
fn a_repository_is_imported_as_it_is_at_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let (part, repo) = (dir.path().join("part"), dir.path().join("shop"));
    for dir in [&part, &repo] {
        std::fs::create_dir(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
    }
    std::fs::write(part.join("core.rs"), "fn core() {}\n").unwrap();
    commit(&part);
    std::fs::create_dir(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/a b.rs"), "fn main() {}\n").unwrap();
    std::fs::write(repo.join("empty"), "").unwrap();
    std::os::unix::fs::symlink("empty", repo.join("link")).unwrap();
    let from = part.to_str().unwrap();
    git(&repo, &["submodule", "--quiet", "add", from, "vendor/part"]);
    commit(&repo);
    std::fs::write(repo.join("not committed"), "no").unwrap();
    std::fs::write(repo.join("vendor/part/core.rs"), "not committed").unwrap();

    let data = dir.path().join("files.db");
    let import = |from: &Path| files(&data, &["import", from.to_str().unwrap()]);
    let said = |done: &Output| String::from_utf8(done.stdout.clone()).unwrap();
    let first = import(&repo);
    assert!(
        said(&first).starts_with("shop: 4 files of commit "),
        "{first:?}"
    );
    let at = |said: &str| said.trim_end().rsplit(' ').next().unwrap().to_owned();
    let made = at(&said(&first));
    assert_eq!(made.len(), 8);
    let left_out = String::from_utf8(first.stderr).unwrap();
    assert_eq!(left_out, "left out link: a link\n");
    assert_eq!(at(&said(&import(&repo.join("src/..")))), made);

    git(&repo, &["rm", "-q", "empty"]);
    git(&repo, &["commit", "-qm", "less"]);
    let second = said(&import(&repo));
    assert!(second.starts_with("shop: 3 files"), "{second}");
    assert_ne!(at(&second), made);

    let bad = files(
        &data,
        &["import", repo.to_str().unwrap(), "--commit", "--help"],
    );
    assert!(!bad.status.success());
    let none = import(dir.path());
    assert!(!none.status.success(), "{none:?}");
}
