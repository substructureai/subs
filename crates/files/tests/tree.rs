use substructure_files::{Error, Files, Kind, Memory};

fn text(name: &str) -> Option<String> {
    Some(format!("text/{name}"))
}

#[tokio::test]
async fn a_write_makes_its_directories_and_a_new_root() {
    let files = Files::new(Memory::default());
    let (root, entry) = files
        .write(None, "/a/b/notes.txt", b"one\ntwo".to_vec(), text("plain"))
        .await
        .unwrap();
    assert_eq!(
        (entry.name.as_str(), entry.size, entry.lines),
        ("notes.txt", 7, Some(2))
    );
    let (read, bytes) = files.read(Some(&root), "a/./b/notes.txt").await.unwrap();
    assert_eq!((read, bytes), (entry, b"one\ntwo".to_vec()));
    let listed = files.list(Some(&root), "a").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].name.as_str(), listed[0].kind), ("b", Kind::Dir));
    let (again, _) = files
        .write(
            Some(&root),
            "a/b/notes.txt",
            b"one\ntwo".to_vec(),
            text("plain"),
        )
        .await
        .unwrap();
    assert_eq!(again, root, "the same tree has the same root");
}

#[tokio::test]
async fn a_change_keeps_the_old_root_whole() {
    let files = Files::new(Memory::default());
    let (first, _) = files
        .write(None, "a.txt", b"1".to_vec(), None)
        .await
        .unwrap();
    let (second, _) = files
        .write(Some(&first), "a.txt", b"2".to_vec(), None)
        .await
        .unwrap();
    assert_eq!(files.read(Some(&first), "a.txt").await.unwrap().1, b"1");
    assert_eq!(files.read(Some(&second), "a.txt").await.unwrap().1, b"2");
}

#[tokio::test]
async fn entries_are_sorted_and_binary_is_not_text() {
    let files = Files::new(Memory::default());
    let (root, _) = files
        .write(None, "b.bin", vec![0, 1, 2], None)
        .await
        .unwrap();
    let (root, _) = files
        .write(Some(&root), "a.txt", b"x".to_vec(), None)
        .await
        .unwrap();
    let listed = files.list(Some(&root), "").await.unwrap();
    let names: Vec<&str> = listed.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["a.txt", "b.bin"]);
    assert!(!listed[1].is_text());
}

#[tokio::test]
async fn paths_that_are_not_there_or_wrong_are_refused() {
    let files = Files::new(Memory::default());
    let (root, _) = files
        .write(None, "a/b.txt", b"x".to_vec(), None)
        .await
        .unwrap();
    let root = Some(root.as_str());
    assert_eq!(
        files.read(root, "a/c.txt").await,
        Err(Error::NotFound("a/c.txt".into()))
    );
    assert_eq!(files.read(root, "a").await, Err(Error::IsDir("a".into())));
    assert_eq!(
        files.list(root, "a/b.txt").await,
        Err(Error::NotDir("a/b.txt".into()))
    );
    let under_a_file = files.write(root, "a/b.txt/c", b"x".to_vec(), None).await;
    assert_eq!(under_a_file, Err(Error::NotDir("a/b.txt".into())));
    let over_a_dir = files.write(root, "a", b"x".to_vec(), None).await;
    assert_eq!(over_a_dir, Err(Error::IsDir("a".into())));
    let up = files.read(root, "../etc/passwd").await;
    assert_eq!(up, Err(Error::BadPath("../etc/passwd".into())));
    assert_eq!(files.find(None, "a").await, Ok(None));
}

#[tokio::test]
async fn the_changed_files_of_two_trees_are_those_that_differ() {
    let files = Files::new(Memory::default());
    let tree = async |list: &[(&str, &str)]| {
        let list = list
            .iter()
            .map(|(path, text)| (path.to_string(), text.as_bytes().to_vec()));
        files.build(list.collect()).await.unwrap()
    };
    let from = tree(&[("a/same", "1"), ("a/x", "1"), ("b", "1"), ("gone/c", "1")]).await;
    let to = tree(&[("a/same", "1"), ("a/x", "2"), ("b/in", "1"), ("new", "1")]).await;
    let changed = async |from: &Option<String>, to: &Option<String>| {
        let changed = files.changed(from.as_deref(), to.as_deref()).await.unwrap();
        let said = changed.iter().map(|file| {
            let said = (file.from.is_some(), file.to.is_some());
            (file.path.clone(), said)
        });
        said.collect::<Vec<_>>()
    };
    let named = |list: &[(&str, (bool, bool))]| {
        list.iter()
            .map(|(path, said)| (path.to_string(), *said))
            .collect::<Vec<_>>()
    };
    let wanted = [
        ("a/x", (true, true)),
        ("b", (true, false)),
        ("b/in", (false, true)),
        ("gone/c", (true, false)),
        ("new", (false, true)),
    ];
    assert_eq!(changed(&from, &to).await, named(&wanted));
    assert_eq!(changed(&from, &from).await, []);
    assert_eq!(changed(&None, &to).await.len(), 4);
}

#[tokio::test]
async fn a_glob_finds_files_below_a_directory() {
    let files = Files::new(Memory::default());
    let mut root = None;
    for path in [
        "src/main.rs",
        "src/lib/mod.rs",
        "README.md",
        "src/notes.txt",
    ] {
        root = Some(
            files
                .write(root.as_deref(), path, b"x".to_vec(), None)
                .await
                .unwrap()
                .0,
        );
    }
    let found = |path: &'static str, glob: &'static str| {
        let (files, root) = (&files, root.clone());
        async move {
            let found = files.glob(root.as_deref(), path, glob).await.unwrap();
            found.into_iter().map(|(path, _)| path).collect::<Vec<_>>()
        }
    };
    assert_eq!(
        found("", "**/*.rs").await,
        ["src/lib/mod.rs", "src/main.rs"]
    );
    assert_eq!(found("", "*.md").await, ["README.md"]);
    assert_eq!(found("src", "*.rs").await, ["main.rs"]);
    let bad = files.glob(root.as_deref(), "", "a[").await;
    assert!(matches!(bad, Err(Error::BadGlob(..))));
}

#[tokio::test]
async fn a_remove_drops_the_directories_it_leaves_empty() {
    let files = Files::new(Memory::default());
    let (root, _) = files
        .write(None, "a/b/c.txt", b"x".to_vec(), None)
        .await
        .unwrap();
    let (both, _) = files
        .write(Some(&root), "a/d.txt", b"y".to_vec(), None)
        .await
        .unwrap();
    let left = files.remove(Some(&both), "a/b/c.txt").await.unwrap();
    let listed = files.list(left.as_deref(), "a").await.unwrap();
    let names: Vec<&str> = listed.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["d.txt"]);
    assert_eq!(files.remove(Some(&root), "a/b").await, Ok(None));
    let missing = files.remove(Some(&root), "a/x").await;
    assert_eq!(missing, Err(Error::NotFound("a/x".into())));
    let below = files.remove(Some(&root), "a/b/c.txt/d").await;
    assert_eq!(below, Err(Error::NotDir("a/b/c.txt".into())));
}
