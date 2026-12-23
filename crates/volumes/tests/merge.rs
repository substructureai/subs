mod support;

use substructure_volumes::{Can, Change, Error, MAIN, Merged};
use support::*;

/// A volume with `a` and `b`, a line apart, and what is made to each side
/// of it.
struct Two {
    acme: Acme,
    volume: String,
    base: String,
}

impl Two {
    async fn new() -> Self {
        let acme = acme().await;
        let volume = acme.anas("code").await;
        acme.write(&acme.ana, &volume, "text", "1\n2\n3\n4\n5\n")
            .await;
        let base = acme.write(&acme.ana, &volume, "dir/other", "o\n").await;
        Self {
            acme,
            volume,
            base: base.snapshot,
        }
    }

    async fn side(&self, changes: Vec<Change>) -> String {
        let (all, ana) = (&self.acme.all, &self.acme.ana);
        let made = all.change(ana, &self.volume, &self.base, changes, none());
        made.await.unwrap().snapshot
    }

    async fn merge(&self, from: &str, into: &str) -> Merged {
        let (all, ana) = (&self.acme.all, &self.acme.ana);
        let merged = all.merge(ana, &self.volume, from, into, none()).await;
        merged.unwrap()
    }

    async fn text(&self, at: &str, path: &str) -> Option<String> {
        let read = self.acme.text_at(&self.acme.ana, &self.volume, at, path);
        read.await.ok()
    }
}

#[tokio::test]
async fn a_merge_has_what_both_sides_changed() {
    let two = Two::new().await;
    let ours = two
        .side(vec![
            edit("text", "1", "one"),
            write("ours", "x"),
            delete("dir"),
        ])
        .await;
    let theirs = two
        .side(vec![edit("text", "5", "five"), write("theirs", "y")])
        .await;
    let made = two.merge(&theirs, &ours).await;
    assert_eq!((made.conflicts.len(), made.moved), (0, false));
    let at = made.snapshot.as_str();
    assert_eq!(two.text(at, "text").await.unwrap(), "one\n2\n3\n4\nfive\n");
    assert_eq!(two.text(at, "ours").await.unwrap(), "x");
    assert_eq!(two.text(at, "theirs").await.unwrap(), "y");
    assert_eq!(two.text(at, "dir/other").await, None);

    let again = two.merge(&theirs, at).await;
    assert_eq!(again.snapshot, at, "it has it all already");
    let next = two.acme.all.change(
        &two.acme.ana,
        &two.volume,
        &theirs,
        vec![edit("text", "five", "5!")],
        none(),
    );
    let next = next.await.unwrap().snapshot;
    let made = two.merge(&next, at).await;
    assert_eq!(made.conflicts, [""; 0], "only what is new since is merged");
    let text = two.text(&made.snapshot, "text").await.unwrap();
    assert_eq!(text, "one\n2\n3\n4\n5!\n");
}

#[tokio::test]
async fn a_branch_moves_only_to_a_merge_with_no_conflicts() {
    let two = Two::new().await;
    let ours = two.side(vec![edit("text", "3", "three")]).await;
    let made = two.merge(&ours, MAIN).await;
    assert_eq!(
        (&made.snapshot, made.moved),
        (&ours, true),
        "no new snapshot"
    );

    let theirs = two.side(vec![edit("text", "3", "THREE")]).await;
    let made = two.merge(&theirs, MAIN).await;
    assert!(!made.moved);
    assert!(made.conflicts[0].starts_with("text: "), "{made:?}");
    let both = "1\n2\n<<<<<<< ours\nthree\n=======\nTHREE\n>>>>>>> theirs\n4\n5\n";
    assert_eq!(two.text(&made.snapshot, "text").await.unwrap(), both);
    let main = two.text(MAIN, "text").await.unwrap();
    assert_eq!(main, "1\n2\nthree\n4\n5\n");

    let fix = vec![write("text", "1\n2\n3!\n4\n5\n")];
    let (all, ana) = (&two.acme.all, &two.acme.ana);
    let fixed = all.change(ana, &two.volume, &made.snapshot, fix, none());
    let fixed = fixed.await.unwrap().snapshot;
    let made = two.merge(&fixed, MAIN).await;
    assert_eq!((made.snapshot, made.moved), (fixed, true));
}

#[tokio::test]
async fn what_can_not_be_combined_is_kept_and_said() {
    let two = Two::new().await;
    let binary = |byte: u8| Change::Write {
        path: "image".into(),
        bytes: vec![0, byte],
        mime: None,
    };
    let ours = two.side(vec![delete("text"), binary(1), edit("dir/other", "o", "p")]);
    let ours = ours.await;
    let theirs = two.side(vec![edit("text", "1", "one"), binary(2), delete("dir")]);
    let theirs = theirs.await;
    let made = two.merge(&theirs, &ours).await;
    let mut paths: Vec<&str> = made
        .conflicts
        .iter()
        .filter_map(|said| said.split(':').next())
        .collect();
    paths.sort_unstable();
    assert_eq!(paths, ["dir/other", "image", "text"]);
    let at = made.snapshot.as_str();
    assert_eq!(two.text(at, "dir/other").await.unwrap(), "p\n");
    assert_eq!(two.text(at, "text").await.unwrap(), "one\n2\n3\n4\n5\n");
    assert_eq!(two.text(at, "image").await.unwrap(), "\0\u{1}");
}

#[tokio::test]
async fn a_file_that_became_a_directory_is_merged() {
    let two = Two::new().await;
    let ours = two.side(vec![write("new", "n")]).await;
    let theirs = two.side(vec![delete("text"), write("text/in", "x")]).await;
    let made = two.merge(&theirs, &ours).await;
    assert_eq!(made.conflicts, [""; 0]);
    assert_eq!(two.text(&made.snapshot, "text/in").await.unwrap(), "x");
}

#[tokio::test]
async fn only_who_manages_a_volume_moves_its_branches() {
    let two = Two::new().await;
    let (all, ana, ben) = (&two.acme.all, &two.acme.ana, &two.acme.ben);
    let share = all.share(ana, &two.volume, "", id(ben), Can::Edit, None);
    share.await.unwrap();
    let side = two.side(vec![write("new", "n")]).await;
    let moved = all.merge(ben, &two.volume, &side, MAIN, none()).await;
    let needs_manage = matches!(
        moved,
        Err(Error::Denied {
            needs: Can::Manage,
            ..
        })
    );
    assert!(needs_manage, "{moved:?}");
    let made = all.merge(ben, &two.volume, MAIN, &side, none()).await;
    assert_eq!(made.unwrap().snapshot, side);
}

#[tokio::test]
async fn a_diff_shows_the_lines_that_changed() {
    let two = Two::new().await;
    let side = two
        .side(vec![
            edit("text", "3", "three"),
            delete("dir"),
            write("new", "n\n"),
        ])
        .await;
    let (all, ana) = (&two.acme.all, &two.acme.ana);
    let diff = async |path| {
        let diff = all.diff(ana, &two.volume, MAIN, &side, path).await.unwrap();
        diff.into_iter().map(|(_, said)| said).collect::<Vec<_>>()
    };
    let text = "--- a/text\n+++ b/text\n@@ -1,5 +1,5 @@\n 1\n 2\n-3\n+three\n 4\n 5\n";
    let gone = "--- a/dir/other\n+++ /dev/null\n@@ -1 +0,0 @@\n-o\n";
    let new = "--- /dev/null\n+++ b/new\n@@ -0,0 +1 @@\n+n\n";
    assert_eq!(diff("").await, [gone, new, text]);
    assert_eq!(diff("dir").await, [gone]);
    assert!(diff("di").await.is_empty());
}
