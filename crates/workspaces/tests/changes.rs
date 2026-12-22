mod support;

use substructure_files::Error as Files;
use substructure_workspaces::{Can, Change, Edit, Error, Reach, Workspaces};
use support::*;

#[tokio::test]
async fn each_change_makes_a_version_that_says_who_did_what() {
    let acme = acme().await;
    let notes = acme.all.create(&acme.ana, "notes", None).await.unwrap();
    assert_eq!((notes.version, notes.owner.as_str()), (0, id(&acme.ana)));
    let first = acme.write(&acme.ana, &notes.id, "a.csv", "a,1\n").await;
    assert_eq!((first.version, first.path.as_str()), (1, "a.csv"));

    let mut claude = connect(id(&acme.ana), Can::Edit, Reach::Everything);
    claude.name = "Claude Code".into();
    let claude = acme.all.connect(&acme.ana, claude).await.unwrap();
    let claude = acme.all.agent(&claude.secret).await.unwrap();
    let edited = acme.all.change(&claude, &notes.id, edit("a.csv", "1", "2"));
    assert_eq!(edited.await.unwrap().version, 2);
    let same = acme.all.change(&claude, &notes.id, edit("a.csv", "2", "2"));
    assert_eq!(same.await.unwrap().version, 2, "it changed nothing");
    acme.write(&acme.ana, &notes.id, "b.md", "b").await;

    let seen = acme.all.history(&acme.ana, &notes.id, "a.csv", 9).await;
    let seen = seen.unwrap();
    let ana = Some(id(&acme.ana));
    let seen: Vec<_> = seen
        .iter()
        .map(|v| {
            (
                v.number,
                v.op.as_str(),
                v.agent.as_deref(),
                v.person.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (2, "edit", Some("Claude Code"), ana),
            (1, "write", None, ana)
        ]
    );
    let all = acme.all.history(&acme.ana, &notes.id, "", 2).await.unwrap();
    assert_eq!(all.iter().map(|v| v.number).collect::<Vec<_>>(), [3, 2]);
    let then = acme.text_at(&acme.ana, &notes.id, "a.csv", Some(1)).await;
    assert_eq!(then.unwrap(), "a,1\n");
    let never = acme.text_at(&acme.ana, &notes.id, "a.csv", Some(9)).await;
    assert!(matches!(never, Err(Error::NoVersion(9))));
}

#[tokio::test]
async fn a_file_is_replaced_only_as_it_was_read() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let notes = all.create(ana, "notes", None).await.unwrap().id;
    acme.write(ana, &notes, "a.md", "one").await;
    let blind = all.change(ana, &notes, write("a.md", "two")).await;
    assert!(matches!(blind, Err(Error::NeedsVersion { now: 1, .. })));

    let replace = |text: &str, since| Change::Write {
        path: "a.md".into(),
        bytes: text.into(),
        mime: None,
        if_version: Some(since),
    };
    acme.write(ana, &notes, "other.md", "x").await;
    let kept = all.change(ana, &notes, replace("two", 1)).await.unwrap();
    assert_eq!(kept.version, 3, "another file's change does not matter");
    let stale = all.change(ana, &notes, replace("three", 1)).await;
    assert!(matches!(
        stale,
        Err(Error::Stale {
            since: 1,
            now: 3,
            ..
        })
    ));
    assert_eq!(acme.text(ana, &notes, "a.md").await.unwrap(), "two");
    let delete = Change::Delete {
        path: "a.md".into(),
    };
    all.change(ana, &notes, delete).await.unwrap();
    let back = all.change(ana, &notes, replace("three", 3)).await;
    assert!(matches!(back, Err(Error::Stale { .. })), "it was deleted");
}

#[tokio::test]
async fn edits_are_all_made_or_none() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let notes = all.create(ana, "notes", None).await.unwrap().id;
    acme.write(ana, &notes, "a.md", "one two").await;
    let edits = |last: &str| Change::Edit {
        path: "a.md".into(),
        edits: [("one", "1"), (last, "2")]
            .map(|(old, new)| Edit {
                old: old.into(),
                new: new.into(),
                all: false,
            })
            .into(),
    };
    let failed = all.change(ana, &notes, edits("three")).await;
    assert!(matches!(failed, Err(Error::Files(Files::NoMatch))));
    assert_eq!(acme.text(ana, &notes, "a.md").await.unwrap(), "one two");
    let made = all.change(ana, &notes, edits("two")).await.unwrap();
    assert_eq!(made.version, 2);
    assert_eq!(acme.text(ana, &notes, "a.md").await.unwrap(), "1 2");
}

#[tokio::test]
async fn a_copy_of_an_old_version_restores_it_and_a_delete_can_be_undone() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let notes = all.create(ana, "notes", None).await.unwrap().id;
    acme.write(ana, &notes, "d/a.md", "one").await;
    acme.write(ana, &notes, "d/b.md", "two").await;
    let delete = Change::Delete { path: "d".into() };
    let gone = all.change(ana, &notes, delete).await.unwrap();
    assert_eq!((gone.version, gone.entry), (3, None));
    assert_eq!(all.files_in(ana, &notes, "", None, None).await.unwrap(), []);

    let restore = |path: &str, version| Change::Copy {
        from: path.into(),
        to: path.into(),
        version: Some(version),
    };
    all.change(ana, &notes, restore("d", 2)).await.unwrap();
    assert_eq!(acme.text(ana, &notes, "d/b.md").await.unwrap(), "two");
    let whole = all.change(ana, &notes, restore("", 1)).await.unwrap();
    assert_eq!(whole.version, 5);
    let found = all.files_in(ana, &notes, "", Some("**"), None).await;
    let found: Vec<String> = found.unwrap().into_iter().map(|(path, _)| path).collect();
    assert_eq!(found, ["d/a.md"]);
    let missing = all.change(ana, &notes, restore("d/b.md", 1)).await;
    assert!(matches!(missing, Err(Error::Files(Files::NotFound(_)))));
}

#[tokio::test]
async fn a_fork_starts_at_a_version_is_private_and_goes_its_own_way() {
    let acme = acme().await;
    let (all, ana, ben) = (&acme.all, &acme.ana, &acme.ben);
    let plan = acme.anas("plan").await;
    acme.write(ana, &plan, "a.md", "one").await;
    all.change(ana, &plan, edit("a.md", "one", "two"))
        .await
        .unwrap();
    all.share(ana, &plan, "", id(ben), Can::Read, None)
        .await
        .unwrap();

    let fork = all.fork(ben, &plan, Some(1), "mine").await.unwrap();
    assert_eq!(fork.forked_from, Some((plan.clone(), 1)));
    assert_eq!((fork.version, &fork.owner), (1, &acme.team));
    assert_eq!(acme.text(ben, &fork.id, "a.md").await.unwrap(), "one");
    assert!(acme.hidden(ana, &fork.id).await);
    all.change(ben, &fork.id, edit("a.md", "one", "three"))
        .await
        .unwrap();
    assert_eq!(acme.text(ana, &plan, "a.md").await.unwrap(), "two");
    assert_eq!(acme.text(ben, &fork.id, "a.md").await.unwrap(), "three");
}

#[tokio::test]
async fn a_deleted_workspace_is_gone_until_it_is_restored() {
    let acme = acme().await;
    let (chat, chats) = acme.chat().await;
    acme.write(&chat, &chats, "a.md", "x").await;
    let by_group = acme.all.set_deleted(&chat, &chats, true).await;
    assert!(matches!(by_group, Err(Error::Denied { .. })));

    acme.all
        .set_deleted(&acme.bot_agent, &chats, true)
        .await
        .unwrap();
    assert!(acme.hidden(&chat, &chats).await);
    assert!(acme.hidden(&acme.dana, &chats).await);
    let restore = acme.all.set_deleted(&acme.bot_agent, &chats, false);
    restore.await.unwrap();
    assert_eq!(acme.text(&chat, &chats, "a.md").await.unwrap(), "x");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_at_once_are_all_kept() {
    let acme = acme().await;
    let notes = acme.all.create(&acme.ana, "notes", None).await.unwrap().id;
    acme.write(&acme.ana, &notes, "a.md", "0 1 2 3 4 5 6 7 8 9")
        .await;
    let all: Vec<_> = (0..10)
        .map(|n| {
            let (all, ana): (Workspaces, _) = (acme.all.clone(), acme.ana.clone());
            let notes = notes.clone();
            tokio::spawn(async move {
                let new = format!("n{n}");
                all.change(&ana, &notes, edit("a.md", &n.to_string(), &new))
                    .await
            })
        })
        .collect();
    let mut versions = Vec::new();
    for change in all {
        versions.push(change.await.unwrap().unwrap().version);
    }
    versions.sort_unstable();
    assert_eq!(versions, (2..=11).collect::<Vec<u64>>());
    let text = acme.text(&acme.ana, &notes, "a.md").await.unwrap();
    assert_eq!(text, "n0 n1 n2 n3 n4 n5 n6 n7 n8 n9");
}

#[tokio::test]
async fn the_file_keeps_everything_when_it_is_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("files.db");
    let all = Workspaces::open(&path).unwrap();
    let ana = person(&all, "Ana").await;
    let notes = all.create(&ana, "notes", None).await.unwrap().id;
    all.change(&ana, &notes, write("a.md", "x")).await.unwrap();
    drop(all);

    let all = Workspaces::open(&path).unwrap();
    let read = all.read(&ana, &notes, "a.md", None).await.unwrap();
    assert_eq!((read.bytes.as_slice(), read.version), (&b"x"[..], 1));
}
