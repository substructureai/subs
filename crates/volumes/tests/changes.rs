mod support;

use substructure_files::Error as Files;
use substructure_volumes::{Can, Error, MAIN, Metadata, Reach, Volumes};
use support::*;

#[tokio::test]
async fn a_deleted_volume_is_gone_until_it_is_restored() {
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

#[tokio::test]
async fn a_name_from_another_system_is_always_the_same_person() {
    let acme = acme().await;
    let gus = acme.all.person("chat:U9").await.unwrap();
    assert_eq!(acme.all.person("chat:U9").await.unwrap(), gus);
    assert_eq!(acme.all.person("slack:U1").await.unwrap(), id(&acme.ana));
}

#[tokio::test]
async fn each_change_makes_a_snapshot_that_says_who_did_what() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let notes = all.create(ana, "notes", None, none()).await.unwrap();
    assert_eq!(notes.owner, id(ana));
    let notes = notes.id;
    let first = acme.write(ana, &notes, "a.csv", "a,1\n").await;
    assert_eq!(first.paths[0].0, "a.csv");

    let mut claude = connect(id(ana), Can::Edit, Reach::Everything);
    claude.name = "Claude Code".into();
    let claude = all.connect(ana, claude).await.unwrap();
    let claude = all.agent(&claude.secret).await.unwrap();
    let edited = acme.change(&claude, &notes, edit("a.csv", "1", "2")).await;
    let edited = edited.unwrap().snapshot;
    let same = acme.change(&claude, &notes, edit("a.csv", "2", "2")).await;
    let same = same.unwrap();
    assert_eq!((same.snapshot, same.paths.len()), (edited.clone(), 0));
    let last = acme.write(ana, &notes, "b.md", "b").await.snapshot;

    assert_eq!(all.branches(ana, &notes).await.unwrap(), [MAIN]);
    let seen = all.history(ana, &notes, MAIN, "a.csv", 9).await.unwrap();
    let who = Some(id(ana));
    let seen: Vec<_> = seen
        .iter()
        .map(|made| {
            let (agent, person) = (made.agent.as_deref(), made.person.as_deref());
            (made.id.as_str(), made.what.as_str(), agent, person)
        })
        .collect();
    let first = first.snapshot.as_str();
    assert_eq!(
        seen,
        [
            (edited.as_str(), "edit a.csv", Some("Claude Code"), who),
            (first, "write a.csv", None, who)
        ]
    );
    let two = all.history(ana, &notes, MAIN, "", 2).await.unwrap();
    assert_eq!(ids(&two), [last.as_str(), edited.as_str()]);
    let then = all.history(ana, &notes, first, "", 9).await.unwrap();
    assert_eq!(ids(&then), [first]);
    let then = acme.text_at(ana, &notes, first, "a.csv").await;
    assert_eq!(then.unwrap(), "a,1\n");
    let never = acme.text_at(ana, &notes, "nope", "a.csv").await;
    assert!(matches!(never, Err(Error::NoRef(at)) if at == "nope"));
}

#[tokio::test]
async fn a_change_leaves_the_snapshot_it_was_made_to_and_every_branch() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let notes = all.create(ana, "notes", None, none()).await.unwrap().id;
    let base = acme.write(ana, &notes, "a", "one").await.snapshot;
    let change = async |at: &str, change| {
        let made = all.change(ana, &notes, at, vec![change], none()).await;
        made.unwrap().snapshot
    };
    let one = change(&base, edit("a", "one", "two")).await;
    let next = change(&one, write("b", "new")).await;
    let other = change(&base, edit("a", "one", "three")).await;
    for (at, text) in [
        (MAIN, "one"),
        (&base, "one"),
        (&next, "two"),
        (&other, "three"),
    ] {
        assert_eq!(acme.text_at(ana, &notes, at, "a").await.unwrap(), text);
    }
    let seen = all.history(ana, &notes, &next, "", 9).await.unwrap();
    assert_eq!(ids(&seen), [next.as_str(), &one, &base]);
}

#[tokio::test]
async fn changes_make_one_snapshot_or_none() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let notes = all.create(ana, "notes", None, none()).await.unwrap().id;
    let base = acme.write(ana, &notes, "a.md", "one two").await.snapshot;
    let change = |last: &str| {
        let changes = vec![
            edit("a.md", "one", "1"),
            write("b.md", "new"),
            edit("a.md", last, "2"),
        ];
        all.change(ana, &notes, MAIN, changes, none())
    };
    let failed = change("three").await;
    assert!(matches!(failed, Err(Error::Edit(path, Files::NoMatch)) if path == "a.md"));
    let made = change("two").await.unwrap();
    let paths: Vec<&str> = made.paths.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, ["b.md", "a.md"]);
    let text = acme.text_at(ana, &notes, &made.snapshot, "a.md").await;
    assert_eq!(text.unwrap(), "1 2");
    let made = all.snapshot(ana, &notes, &made.snapshot).await.unwrap();
    assert_eq!(made.parent, Some(base));
    assert_eq!(made.what, "edit a.md, write b.md");
}

#[tokio::test]
async fn a_copy_from_an_old_snapshot_restores_it() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let notes = all.create(ana, "notes", None, none()).await.unwrap().id;
    let first = acme.write(ana, &notes, "d/a.md", "one").await.snapshot;
    let second = acme.write(ana, &notes, "d/b.md", "two").await.snapshot;
    let gone = acme.change(ana, &notes, delete("d")).await.unwrap();
    assert_eq!(gone.paths, [("d".into(), None)]);
    assert_eq!(all.files_in(ana, &notes, MAIN, "", None).await.unwrap(), []);

    let restore =
        |path: &str, at: &str| acme.change(ana, &notes, copy(path, Some((ana, &notes, at)), path));
    restore("d", &second).await.unwrap();
    assert_eq!(acme.text(ana, &notes, "d/b.md").await.unwrap(), "two");
    restore("", &first).await.unwrap();
    let found = all.files_in(ana, &notes, MAIN, "", Some("**")).await;
    let found: Vec<String> = found.unwrap().into_iter().map(|(path, _)| path).collect();
    assert_eq!(found, ["d/a.md"]);
    let missing = restore("d/b.md", &first).await;
    assert!(matches!(missing, Err(Error::Files(Files::NotFound(_)))));
}

#[tokio::test]
async fn a_copy_from_another_volume_needs_a_view_of_it() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let mine = all.create(ana, "mine", None, none()).await.unwrap().id;
    acme.write(ana, &mine, "d/in/a", "one").await;
    acme.write(ana, &mine, "b", "two").await;
    let plan = acme.anas("plan").await;
    let share = all.share(ana, &plan, "", id(&acme.ben), Can::Manage, None);
    share.await.unwrap();
    let from = |by, from, to| vec![copy(from, Some((by, &mine, MAIN)), to)];
    let ben = all.change(&acme.ben, &plan, MAIN, from(&acme.ben, "b", "b"), none());
    assert!(gone(&ben.await, &mine));
    let made = all
        .change(ana, &plan, MAIN, from(ana, "d", "x"), none())
        .await;
    let made = made.unwrap().snapshot;
    let read = acme.text_at(&acme.ben, &plan, &made, "x/in/a").await;
    assert_eq!(read.unwrap(), "one", "it is the team's now");
    let made = all
        .change(ana, &plan, MAIN, from(ana, "", ""), none())
        .await;
    let made = made.unwrap().snapshot;
    let read = acme.text_at(&acme.ben, &plan, &made, "b").await;
    assert_eq!(read.unwrap(), "two");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_merged_at_once_are_all_kept() {
    let acme = acme().await;
    let notes = acme.anas("notes").await;
    let lines: String = (0..10).map(|n| format!("{n}\n\n")).collect();
    acme.write(&acme.ana, &notes, "a.md", &lines).await;
    let made: Vec<_> = (0..10)
        .map(|n| {
            let (all, ana): (Volumes, _) = (acme.all.clone(), acme.ana.clone());
            let notes = notes.clone();
            tokio::spawn(async move {
                let change = vec![edit("a.md", &format!("{n}\n"), &format!("n{n}\n"))];
                let made = all.change(&ana, &notes, MAIN, change, none()).await?;
                all.merge(&ana, &notes, &made.snapshot, MAIN, none()).await
            })
        })
        .collect();
    for made in made {
        let made = made.await.unwrap().unwrap();
        assert!(made.moved && made.conflicts.is_empty(), "{made:?}");
    }
    let text = acme.text(&acme.ana, &notes, "a.md").await.unwrap();
    let wanted: String = (0..10).map(|n| format!("n{n}\n\n")).collect();
    assert_eq!(text, wanted);
}

#[tokio::test]
async fn the_file_keeps_everything_when_it_is_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("files.db");
    let all = Volumes::open(&path, MAX).unwrap();
    let ana = person(&all, "Ana").await;
    let notes = all.create(&ana, "notes", None, none()).await.unwrap().id;
    let made = all.change(&ana, &notes, MAIN, vec![write("a.md", "x")], none());
    let made = made.await.unwrap().snapshot;
    drop(all);

    let all = Volumes::open(&path, MAX).unwrap();
    let read = all.read(&ana, &notes, &made, "a.md").await.unwrap();
    assert_eq!((read.bytes.as_slice(), read.snapshot), (&b"x"[..], made));
}

#[test]
fn a_file_of_another_version_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("files.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 2).unwrap();
    assert!(matches!(Volumes::open(&path, MAX), Err(Error::Stopped(_))));
}

#[tokio::test]
async fn metadata_is_kept_with_a_snapshot_and_a_volume_and_finds_it() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let from = |session| Metadata::from([("subs.session", session), ("kind", "chat")]);
    let one = all.create(ana, "one", None, from("s1")).await.unwrap();
    all.create(ana, "two", None, from("s2")).await.unwrap();
    let found = |with| async { all.list(ana, with).await.unwrap() };
    assert_eq!(found([("subs.session", "s1")].into()).await[0], one);
    assert_eq!(found([("kind", "chat")].into()).await.len(), 2);
    let both = [("kind", "chat"), ("subs.session", "s3")];
    assert_eq!(found(both.into()).await, []);
    let again = all.find_or_create(ana, "one", from("s1")).await.unwrap();
    assert_eq!(again, one);
    let new = all.find_or_create(ana, "one", from("s2")).await.unwrap();
    assert_ne!(new.id, one.id);
    assert_eq!(
        all.find_or_create(ana, "one", from("s2")).await.unwrap(),
        new
    );

    let step = Metadata::from([("subs.step", "a/0")]);
    let made = all.change(ana, &one.id, MAIN, vec![write("a", "x")], step.clone());
    let made = made.await.unwrap().snapshot;
    let made = all.snapshot(ana, &one.id, &made).await.unwrap();
    assert_eq!(made.metadata, step);

    let share = all.share(ana, &one.id, "", id(&acme.ben), Can::Edit, None);
    share.await.unwrap();
    let by_ben = all.set_metadata(&acme.ben, &one.id, none()).await;
    assert!(matches!(by_ben, Err(Error::Denied { .. })));
    all.set_metadata(ana, &one.id, none()).await.unwrap();
    assert_eq!(all.list(ana, from("s1")).await.unwrap(), []);
    let long = Metadata::from([("a", "x".repeat(501).as_str())]);
    let long = all.create(ana, "long", None, long).await;
    assert!(matches!(long, Err(Error::Refused(_))));
}

#[tokio::test]
async fn a_file_has_a_most_size_however_it_is_made() {
    let acme = acme().await;
    let (all, ana) = (&acme.all, &acme.ana);
    let notes = all.create(ana, "notes", None, none()).await.unwrap().id;
    acme.write(ana, &notes, "a", &"x".repeat(MAX as usize))
        .await;
    let longer = "x".repeat(MAX as usize + 1);
    acme.write(ana, &notes, "c", "y").await;
    for change in [write("b", &longer), edit("c", "y", &longer)] {
        let made = all.change(ana, &notes, MAIN, vec![change], none()).await;
        assert!(matches!(made, Err(Error::TooBig { size: 1001, .. })));
    }
    let files = vec![("b".to_owned(), longer.into_bytes())];
    let made = all.import(ana, &notes, "x", files, "import", none()).await;
    assert!(matches!(made, Err(Error::TooBig { size: 1001, .. })));
}

#[tokio::test]
async fn an_import_moves_a_branch_to_just_its_files() {
    let acme = acme().await;
    let (all, ana, code) = (&acme.all, &acme.ana, acme.anas("code").await);
    let import = async |by, name: &str, files: &[(&str, &str)]| {
        let files = files.iter();
        let files = files.map(|(path, text)| (path.to_string(), text.as_bytes().to_vec()));
        all.import(by, &code, name, files.collect(), "import", none())
            .await
    };
    let paths = async |at: &str| {
        let all = all.files_in(ana, &code, at, "", Some("**")).await.unwrap();
        all.into_iter().map(|(path, _)| path).collect::<Vec<_>>()
    };
    let first = import(ana, "dev", &[("a/b", "1"), ("c", "2")])
        .await
        .unwrap();
    assert_eq!(
        import(ana, "dev", &[("c", "2"), ("a/b", "1")])
            .await
            .unwrap(),
        first
    );
    let next = import(ana, "dev", &[("a", "now a file")]).await.unwrap();
    assert_eq!(paths("dev").await, ["a"]);
    assert_eq!(paths(&first).await, ["a/b", "c"]);
    assert!(paths(MAIN).await.is_empty());
    let made = all.snapshot(ana, &code, "dev").await.unwrap();
    assert_eq!((made.id, made.parent), (next, Some(first)));
    for bad in [[("x", "1"), ("x/y", "2")], [("../up", "1"), ("b", "2")]] {
        assert!(import(ana, "dev", &bad).await.is_err());
    }

    let share = all.share(ana, &code, "", id(&acme.ben), Can::Edit, None);
    share.await.unwrap();
    let ben = import(&acme.ben, "dev", &[]).await;
    assert!(matches!(
        ben,
        Err(Error::Denied {
            needs: Can::Manage,
            ..
        })
    ));
}

fn ids(snapshots: &[substructure_volumes::Snapshot]) -> Vec<&str> {
    snapshots.iter().map(|made| made.id.as_str()).collect()
}
