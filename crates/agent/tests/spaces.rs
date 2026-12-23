mod support;

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use substructure::{Call, DECIDE};
use substructure_agent::{
    At, FILE_COPY, FILE_DELETE, FILE_EDIT, FILE_HISTORY, FILE_READ, FILE_WRITE, Manifest, Outbox,
    Reads, Shelf, Space, Spaces, answer,
};
use substructure_host::{Owner, Run};
use support::host::*;
use tempfile::tempdir;

fn outbox(dir: &Path) -> Outbox {
    Outbox {
        blobs: blobs(dir),
        tenant: owner().tenant,
    }
}

/// The files at `at` for decision `step` of `branch`, for `request`.
async fn open(dir: &Path, at: &Option<At>, request: &str, branch: &str, step: &str) -> Space {
    let opened = open_as(owner(), dir, at, request, branch, step).await;
    opened.unwrap()
}

async fn open_as(
    owner: Owner,
    dir: &Path,
    at: &Option<At>,
    request: &str,
    branch: &str,
    step: &str,
) -> Result<Space, String> {
    let run = Run {
        host: host(dir, Arc::new(Manifest::default())),
        session: SESSION.into(),
        owner,
        call: Call {
            id: step.into(),
            kind: DECIDE.into(),
            branch: branch.into(),
            maker: Some(branch.into()),
            parent: Some(request.into()),
            root: request.into(),
            cause: None,
            from: None,
            trace: None,
            deadline: None,
        },
        body: Value::Null,
        attempt: 1,
    };
    let spaces = Spaces::new(workspaces(dir), Arc::new(Manifest::default()));
    spaces.open(&run, at.clone(), &[]).await
}

/// What file tool `name` answers.
async fn says(space: &mut Space, name: &str, input: Value) -> Result<String, String> {
    let dir = tempdir().unwrap();
    let answered = answer(space, &outbox(dir.path()), name, &input, Reads::Script).await;
    answered.map(|answer| answer.text)
}

async fn write(space: &mut Space, text: &str) -> Option<At> {
    let input = json!({"path": "a.txt", "text": text});
    says(space, FILE_WRITE, input).await.unwrap();
    space.at().cloned()
}

async fn edit(space: &mut Space, old: &str, new: &str) -> Result<String, String> {
    let input = json!({"path": "a.txt", "old_text": old, "new_text": new});
    says(space, FILE_EDIT, input).await
}

async fn text(space: &Space) -> String {
    String::from_utf8(space.read("a.txt", None).await.unwrap().1).unwrap()
}

#[tokio::test]
async fn a_decision_run_again_does_nothing_twice() {
    let dir = tempdir().unwrap();
    let dir = dir.path();
    let first = async || {
        let mut space = open(dir, &None, "r1", "main", "d1").await;
        let added = space.add("in", "b.csv", b"b".into(), "text/csv").await;
        assert_eq!(added.unwrap(), "in/b.csv");
        write(&mut space, "one one").await
    };
    let at = first().await;
    assert_eq!(first().await, at, "the workspace is the one it made");

    let second = async || {
        let mut space = open(dir, &at, "r1", "main", "d2").await;
        let missed = edit(&mut space, "none", "x").await;
        let edited = edit(&mut space, "one one", "two").await;
        (missed, edited, text(&space).await, space.at().cloned())
    };
    let made = second().await;
    assert!(made.0.is_err() && made.1.is_ok(), "{made:?}");
    assert_eq!(second().await, made, "and what it says is the same");
}

#[tokio::test]
async fn a_change_its_path_does_not_have_is_left_behind() {
    let dir = tempdir().unwrap();
    let dir = dir.path();
    let at = write(&mut open(dir, &None, "r1", "main", "d1").await, "one").await;
    write(&mut open(dir, &at, "r1", "main", "d2").await, "refused").await;

    let mut next = open(dir, &at, "r1", "main", "d3").await;
    assert_eq!(
        text(&next).await,
        "one",
        "d2 was refused, so not on the path"
    );
    assert_ne!(next.at().unwrap().id, at.as_ref().unwrap().id);
    let after = write(&mut next, "three").await;
    let again = open(dir, &at, "r1", "main", "d3").await;
    assert_eq!(
        again.at(),
        after.as_ref(),
        "run again, it has the same fork"
    );

    let other = open(dir, &at, "r2", "main", "d4").await;
    assert_eq!(text(&other).await, "one");
    assert_ne!(other.at().unwrap().id, after.unwrap().id);
}

#[tokio::test]
async fn branches_of_one_request_change_one_file_and_lose_nothing() {
    let dir = tempdir().unwrap();
    let dir = dir.path();
    let at = write(&mut open(dir, &None, "r1", "main", "d1").await, "a b").await;
    let mut one = open(dir, &at, "r1", "sub-1", "d2").await;
    let mut two = open(dir, &at, "r1", "sub-2", "d3").await;
    edit(&mut one, "a", "A").await.unwrap();
    edit(&mut two, "b", "B").await.unwrap();
    assert_eq!(text(&two).await, "A B");
    let lead = open(dir, &at, "r1", "main", "d4").await;
    assert_eq!(text(&lead).await, "A B");
    assert_eq!(lead.at().unwrap().id, at.unwrap().id);
}

#[tokio::test]
async fn requests_at_once_from_one_point_do_not_mix() {
    let dir = tempdir().unwrap();
    let dir = dir.path();
    let at = write(&mut open(dir, &None, "r1", "main", "d1").await, "one").await;
    let mut left = open(dir, &at, "r2", "left", "d2").await;
    let mut right = open(dir, &at, "r3", "right", "d3").await;
    assert_eq!(left.at(), right.at(), "neither has changed anything");
    write(&mut left, "left").await;
    edit(&mut right, "one", "right").await.unwrap();
    assert_eq!(text(&left).await, "left");
    assert_eq!(text(&right).await, "right");
    assert_ne!(left.at().unwrap().id, right.at().unwrap().id);
}

#[tokio::test]
async fn an_owner_never_opens_anothers_files() {
    let dir = tempdir().unwrap();
    let dir = dir.path();
    let named = |tenant: &str, id: &str| Owner {
        tenant: tenant.into(),
        id: id.into(),
    };
    let mut space = open_as(named("a", "b/c"), dir, &None, "r1", "main", "d1").await;
    let at = write(space.as_mut().unwrap(), "secret").await;
    for other in [named("a/b", "c"), named("a", "b"), named("b", "b/c")] {
        let opened = open_as(other, dir, &at, "r1", "main", "d1").await;
        let missing = format!("{} does not exist", at.as_ref().unwrap().id);
        assert_eq!(opened.err(), Some(missing));
    }
}

#[tokio::test]
async fn a_copy_and_a_delete_run_again_do_nothing_twice() {
    let dir = tempdir().unwrap();
    let dir = dir.path();
    let at = write(&mut open(dir, &None, "r1", "main", "d1").await, "one").await;
    let at = write(&mut open(dir, &at, "r1", "main", "d2").await, "two").await;
    let third = async || {
        let mut space = open(dir, &at, "r1", "main", "d3").await;
        let deleted = says(&mut space, FILE_DELETE, json!({"path": "a.txt"})).await;
        let restore = json!({"from": "a.txt", "version": 1});
        let restored = says(&mut space, FILE_COPY, restore).await;
        (deleted, restored, text(&space).await, space.at().cloned())
    };
    let made = third().await;
    assert_eq!(
        made.0.as_ref().unwrap(),
        "Deleted a.txt. It is still in version 2."
    );
    assert_eq!(
        made.1.as_ref().unwrap(),
        "Restored a.txt as it was at version 1."
    );
    assert_eq!(made.2, "one");
    assert_eq!(third().await, made);
}

#[tokio::test]
async fn a_path_sees_the_versions_before_its_own_through_a_fork_and_none_after() {
    let dir = tempdir().unwrap();
    let dir = dir.path();
    let one = write(&mut open(dir, &None, "r1", "main", "d1").await, "one").await;
    let two = write(&mut open(dir, &one, "r1", "main", "d2").await, "two").await;
    write(&mut open(dir, &two, "r1", "main", "d3").await, "three").await;

    let mut fork = open(dir, &two, "r2", "main", "d4").await;
    assert_ne!(fork.at().unwrap().id, two.unwrap().id);
    write(&mut fork, "four").await;
    let history = says(&mut fork, FILE_HISTORY, json!({"path": "a.txt"})).await;
    let history = history.unwrap();
    let versions: Vec<&str> = history
        .lines()
        .map(|line| line.split(',').next().unwrap())
        .collect();
    assert_eq!(versions, ["version 3", "version 2", "version 1"]);
    let read = async |space: &mut Space, version: u64| {
        says(
            space,
            FILE_READ,
            json!({"path": "a.txt", "version": version}),
        )
        .await
    };
    assert_eq!(read(&mut fork, 1).await.unwrap(), "one");
    assert_eq!(read(&mut fork, 3).await.unwrap(), "four");
    assert!(read(&mut fork, 4).await.is_err());
}
