mod support;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use substructure::{BRANCH, Outcome};
use substructure_agent::{Agent, CodeMode, Git, Manifest, Mount, Mounts, RUN_CODE, Source};
use support::host::*;
use support::provider::serve;
use support::*;
use tempfile::tempdir;

/// Commits `files` to the repository in `dir`, in place of what it had.
fn commit(dir: &Path, files: &[(&str, &str)]) {
    let git = |args: &[&str]| {
        let mut git = Command::new("git");
        git.arg("-C").arg(dir);
        git.args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args);
        let done = git.output().unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    match dir.join(".git").exists() {
        true => git(&["rm", "-qr", "."]),
        false => {
            std::fs::create_dir_all(dir).unwrap();
            git(&["init", "-q"]);
        }
    }
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    git(&["add", "-A"]);
    git(&["commit", "-qm", "a change"]);
}

fn shop(path: &Path) -> Mount {
    Mount {
        description: Some("The shop.".into()),
        source: Source::Git(Git {
            path: path.to_owned(),
            commit: "HEAD".into(),
        }),
    }
}

/// A manifest of an agent, `more` set, that reads mount `shop` at `path`.
fn reading(url: &str, path: &Path, more: Agent) -> Manifest {
    let agent = Agent {
        mounts: Some(vec!["shop".into()]),
        ..more
    };
    let mut manifest = manifest(url, vec![("default", agent)], vec![]);
    manifest.mounts.insert("shop".into(), shop(path));
    manifest
}

const SHOP: [(&str, &str); 2] = [
    ("src/cart.rs", "fn total() {}\nfn tax() {}\n"),
    ("README.md", "# Shop\n"),
];

#[tokio::test(flavor = "multi_thread")]
async fn a_model_reads_and_searches_a_mount_but_cannot_change_it() {
    let dir = tempdir().unwrap();
    commit(&dir.path().join("shop"), &SHOP);
    let call = |n: usize, tool: &str, input| tool_use(n, &format!("t{n}"), tool, input);
    let provider = serve(vec![
        asks(&[
            call(
                0,
                "file_write",
                json!({"path": "notes.md", "text": "tax fn\n"}),
            ),
            call(1, "file_list", json!({})),
            call(2, "file_list", json!({"path": "shop/src"})),
            call(3, "file_list", json!({"glob": "**/*.rs"})),
            call(
                4,
                "file_read",
                json!({"path": "shop/src/cart.rs", "start_line": 2}),
            ),
            call(5, "Grep", json!({"pattern": "tax"})),
            call(
                6,
                "Grep",
                json!({"pattern": "fn \\w+", "path": "shop/src", "output_mode": "count"}),
            ),
            call(7, "Grep", json!({"pattern": "tax", "path": "notes.md"})),
            call(8, "file_write", json!({"path": "shop/new.rs", "text": "x"})),
            call(
                9,
                "file_edit",
                json!({"path": "./shop//README.md", "old_text": "Shop", "new_text": "x"}),
            ),
            call(10, "file_delete", json!({"path": "shop"})),
            call(11, "file_copy", json!({"from": "notes.md", "to": "shop/a"})),
            call(
                12,
                "file_copy",
                json!({"from": "shop/README.md", "to": "copy.md"}),
            ),
            call(13, "file_read", json!({"path": "copy.md"})),
            call(14, "file_read", json!({"path": "shop/nope"})),
            call(15, "file_read", json!({"path": "shop/../notes.md"})),
            call(16, "file_read", json!({"path": "shop"})),
        ]),
        answer("Done."),
    ])
    .await;
    let manifest = reading(
        &provider.url,
        &dir.path().join("shop"),
        support::agent(LEAD),
    );
    let host = host(dir.path(), Arc::new(manifest));
    let mut updates = turn_in(&host, SESSION, "default", json!("Look.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    let system = sent[0]["system"].to_string();
    assert!(system.contains("- shop/: The shop."), "{system}");
    let no = "a mounted folder's files can't be changed";
    assert_eq!(
        results(&sent[1]["messages"][2]),
        [
            "Wrote notes.md (7 bytes, 1 line).",
            "notes.md (7 bytes, 1 line)\nshop/",
            "shop/src/cart.rs (26 bytes, 2 lines)",
            "shop/src/cart.rs (26 bytes, 2 lines)",
            "fn tax() {}\n[Lines 2-2 of 2.]",
            "notes.md:1:tax fn\nshop/src/cart.rs:2:fn tax() {}",
            "shop/src/cart.rs:2",
            "notes.md:1:tax fn",
            no,
            no,
            no,
            no,
            "Copied shop/README.md to copy.md.",
            "# Shop\n",
            "shop/nope does not exist",
            "\"shop/../notes.md\" is not a path in the tree",
            "shop is a directory",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_searches_a_mount_beside_what_it_wrote() {
    let code = "const no = (call) => call.then(() => 'changed', () => 'no');
        await tools.file_write({ path: 'notes.md', text: 'tax' });
        const all = await tools.Grep({ pattern: 'tax' });
        const refused = [
            await no(tools.file_write({ path: 'shop/a', text: 'x' })),
            await no(tools.file_delete({ path: 'shop/README.md' })),
            await no(tools.file_copy({ from: 'notes.md', to: 'shop/a' })),
        ];
        await tools.file_copy({ from: 'shop/src/cart.rs', to: 'mine/cart.rs' });
        await tools.file_delete({ path: 'notes.md' });
        const left = await tools.file_list({ glob: '**' });
        return [all, refused.join(), left].join('|');";
    let dir = tempdir().unwrap();
    commit(&dir.path().join("shop"), &SHOP);
    let run = tool_use(0, "t1", RUN_CODE, json!({ "code": code }));
    let provider = serve(vec![asks(&[run]), answer("Done.")]).await;
    let agent = Agent {
        codemode: Some(CodeMode::default()),
        ..support::agent(LEAD)
    };
    let manifest = reading(&provider.url, &dir.path().join("shop"), agent);
    let host = host(dir.path(), Arc::new(manifest));
    let mut updates = turn_in(&host, SESSION, "default", json!("Look.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    let told = results(&sent[1]["messages"][2]).remove(0).to_string();
    let wanted = [
        "notes.md:1:tax\nshop/src/cart.rs:2:fn tax() {}",
        "no,no,no",
        "mine/cart.rs (26 bytes, 2 lines)\nshop/README.md (7 bytes, 1 line)\nshop/src/cart.rs (26 bytes, 2 lines)",
    ];
    assert_eq!(
        told,
        format!("Script finished.\nReturned:\n{}", wanted.join("|"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_mount_is_read_again_when_its_commit_changes_and_kept_when_it_cannot_be() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("shop");
    let mut manifest = Manifest::default();
    manifest.mounts.insert("shop".into(), shop(&path));
    let catalog = Arc::new(manifest);
    let mounts = Mounts::new(workspaces(dir.path()), catalog.clone());
    assert!(mounts.at("tenant", "none").await.is_err());
    assert!(mounts.at("tenant", "shop").await.is_err(), "not there yet");

    commit(&path, &SHOP);
    let first = mounts.at("tenant", "shop").await.unwrap();
    assert_eq!(first.version, 1);
    commit(&path, &[("README.md", "# New\n")]);
    assert_eq!(mounts.at("tenant", "shop").await.unwrap(), first);
    let later = Duration::from_secs(61);
    tokio::time::advance(later).await;
    let second = mounts.at("tenant", "shop").await.unwrap();
    assert_eq!((&second.id, second.version), (&first.id, 2));
    tokio::time::advance(later).await;
    assert_eq!(mounts.at("tenant", "shop").await.unwrap(), second);

    let restarted = Mounts::new(workspaces(dir.path()), catalog);
    assert_eq!(restarted.at("tenant", "shop").await.unwrap(), second);
    let other = restarted.at("other", "shop").await.unwrap();
    assert_ne!(other.id, second.id, "each tenant has its own");

    std::fs::rename(&path, dir.path().join("away")).unwrap();
    tokio::time::advance(later).await;
    assert_eq!(mounts.at("tenant", "shop").await.unwrap(), second);
}
