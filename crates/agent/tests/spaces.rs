mod support;

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use substructure::{Call, DECIDE};
use substructure_agent::{
    At, FILE_EDIT, FILE_WRITE, Manifest, Reads, Shelf, Space, Spaces, answer,
};
use substructure_host::{Owner, Run};
use support::host::*;
use tempfile::tempdir;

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
    let spaces = Spaces::new(workspaces(dir));
    spaces.open(&run, at.clone()).await
}

async fn write(space: &mut Space, text: &str) -> Option<At> {
    let input = serde_json::json!({"path": "a.txt", "text": text});
    let wrote = answer(space, FILE_WRITE, &input, Reads::Script).await;
    wrote.map_err(|reason| panic!("{reason}")).ok();
    space.at().cloned()
}

async fn edit(space: &mut Space, old: &str, new: &str) -> Result<String, String> {
    let input = serde_json::json!({"path": "a.txt", "old_text": old, "new_text": new});
    let edited = answer(space, FILE_EDIT, &input, Reads::Script).await;
    edited.map(|answer| answer.text)
}

async fn text(space: &Space) -> String {
    String::from_utf8(space.read("a.txt").await.unwrap().1).unwrap()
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
