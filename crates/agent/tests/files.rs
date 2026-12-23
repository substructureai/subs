mod support;

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;
use substructure::{Action, BRANCH, Event, Fork, NewCall, Outcome, Position, Reset};
use substructure_agent::{
    Agent, At, CodeMode, FILES, Manifest, McpServer, RUN_CODE, Subagent, person,
};
use substructure_host::Host;
use substructure_workspaces::{Caller, Change, Metadata};
use support::host::*;
use support::provider::serve;
use support::{FILE_TOOLS, LEAD, all_tools, last_said, manifest, mcp, results};
use tempfile::tempdir;

const ORDERS: &[u8] = b"id,total\nA1,10\nA2,20\n";

/// `agent` as agent `default`, on Anthropic block `claude` at `url`.
fn agent_at(url: &str, agent: Agent) -> Arc<Manifest> {
    Arc::new(manifest(url, vec![("default", agent)], vec![]))
}

/// Each workspace and version the branch's config nodes set, in order.
async fn moves(host: &Host) -> Vec<At> {
    let configs = configs(host, SESSION).await;
    let moved = configs.iter().map(|node| &node["config"]["workspace"]);
    let moved = moved.filter(|at| at.is_object());
    moved.map(|at| At::deserialize(at).unwrap()).collect()
}

/// The text of `path` at `at`, as the owner reads it.
async fn text(dir: &Path, at: &At, path: &str) -> String {
    let all = workspaces(dir);
    let owner = Caller::Person(all.person(&person(&owner())).await.unwrap());
    let read = all.read(&owner, &at.id, path, Some(at.version)).await;
    String::from_utf8(read.unwrap().bytes).unwrap()
}

/// The file calls on the log: each one's tool call id, name and outcome.
async fn file_calls(host: &Host) -> Vec<(String, String, Outcome)> {
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let mut opened = Vec::new();
    for event in &events {
        if let Event::CallOpened { call, body, .. } = event
            && call.kind == FILES
        {
            let closed = events.iter().find_map(|event| match event {
                Event::CallClosed {
                    call: done,
                    outcome,
                    ..
                } if done.id == call.id => Some(*outcome),
                _ => None,
            });
            let id = body["tool_call_id"].as_str().unwrap().to_owned();
            let name = body["name"].as_str().unwrap().to_owned();
            opened.push((id, name, closed.unwrap()));
        }
    }
    opened
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_edits_an_attachment_in_place_and_the_old_one_is_kept() {
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), ORDERS, "text/csv", "orders.csv").await;
    let path = "attachments/orders.csv";
    let edit = json!({"path": path, "old_text": "A2,20", "new_text": "A2,25"});
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "file_edit", edit)]),
        asks(&[tool_use(0, "t2", "file_read", json!({ "path": path }))]),
        answer("A2 is now 25."),
    ])
    .await;
    let host = host(dir.path(), agent_at(&provider.url, support::agent(LEAD)));

    let asked = asking("Make A2 25.", vec![orders]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    assert_eq!(all_tools(&sent[0]), FILE_TOOLS);
    let content = &sent[0]["messages"][0]["content"];
    assert_eq!(content[1]["type"], "document");
    assert_eq!(
        content[2]["text"],
        "The file above is attachments/orders.csv."
    );
    let edited = "Replaced 1 match. Now attachments/orders.csv (text/csv, 21 bytes, 3 lines).";
    assert_eq!(results(&sent[1]["messages"][2]), [edited]);
    assert_eq!(
        results(&sent[2]["messages"][4]),
        ["id,total\nA1,10\nA2,25\n"]
    );
    let moves = moves(&host).await;
    assert_eq!(moves.len(), 2, "one change each to add and to edit");
    assert_eq!(moves[0].id, moves[1].id);
    assert_eq!(
        text(dir.path(), &moves[0], path).await,
        "id,total\nA1,10\nA2,20\n"
    );
    assert_eq!(
        text(dir.path(), &moves[1], path).await,
        "id,total\nA1,10\nA2,25\n"
    );
    assert_eq!(
        config_of(&host, SESSION).await.workspace.as_ref(),
        Some(&moves[1])
    );
    let calls = file_calls(&host).await;
    let named = |calls: &[(String, String, Outcome)]| {
        let names = calls
            .iter()
            .map(|(id, name, outcome)| (id.clone(), name.clone(), *outcome));
        names.collect::<Vec<_>>()
    };
    assert_eq!(
        named(&calls),
        [
            ("t1".into(), "file_edit".into(), Outcome::Ok),
            ("t2".into(), "file_read".into(), Outcome::Ok),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_writes_and_lists_files_and_a_failed_edit_says_why() {
    let dir = tempdir().unwrap();
    let write = json!({"path": "out/summary.md", "text": "# Sum\nAll good.\n"});
    let edit = json!({"path": "out/summary.md", "old_text": "missing", "new_text": "x"});
    let twice = json!({"path": "out/summary.md", "old_text": "o", "new_text": "0"});
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "file_write", write)]),
        asks(&[
            tool_use(0, "t2", "file_list", json!({})),
            tool_use(1, "t3", "file_list", json!({"glob": "**/*.md"})),
            tool_use(2, "t4", "file_edit", edit),
            tool_use(3, "t5", "file_edit", twice),
            tool_use(4, "t6", "file_read", json!({"path": "nope.txt"})),
            tool_use(
                5,
                "t7",
                "Grep",
                json!({"pattern": "good", "-i": true, "-C": 1}),
            ),
            tool_use(
                6,
                "t8",
                "Grep",
                json!({"pattern": "o", "output_mode": "count"}),
            ),
            tool_use(7, "t9", "Grep", json!({"pattern": "(", "path": "out"})),
        ]),
        answer("Written."),
    ])
    .await;
    let host = host(dir.path(), agent_at(&provider.url, support::agent(LEAD)));

    let mut updates = turn_in(&host, SESSION, "default", json!("Write it.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    let wrote = "Wrote out/summary.md (16 bytes, 2 lines).";
    assert_eq!(results(&sent[1]["messages"][2]), [wrote]);
    let mut said = results(&sent[2]["messages"][4]);
    assert!(said.remove(7).starts_with("the pattern is not valid"));
    assert_eq!(
        said,
        [
            "out/",
            "out/summary.md (16 bytes, 2 lines)",
            "old_text is not in out/summary.md. It must match the file exactly, spaces and line \
             breaks included.",
            "old_text is in out/summary.md 2 times. Give more of the text around it, or set \
             replace_all.",
            "nope.txt does not exist",
            "out/summary.md-1-# Sum\nout/summary.md:2:All good.",
            "out/summary.md:1",
        ]
    );
    let outcomes: Vec<Outcome> = file_calls(&host).await.into_iter().map(|c| c.2).collect();
    use Outcome::{Error, Ok};
    assert_eq!(outcomes, [Ok, Ok, Ok, Error, Error, Error, Ok, Ok, Error]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_attachments_directory_is_a_setting() {
    let dir = tempdir().unwrap();
    let notes = attach(dir.path(), b"hi\n", "text/plain", "notes.txt").await;
    let provider = serve(vec![answer("Seen.")]).await;
    let agent = Agent {
        attachments_dir: Some("inbox/today".into()),
        ..support::agent(LEAD)
    };
    let host = host(dir.path(), agent_at(&provider.url, agent));

    let mut updates = turn_in(&host, SESSION, "default", asking("See.", vec![notes])).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let said = last_said(&provider.sent()[0]).to_owned();
    assert_eq!(said, "The file above is inbox/today/notes.txt.");
    let moves = moves(&host).await;
    assert_eq!(
        text(dir.path(), &moves[0], "inbox/today/notes.txt").await,
        "hi\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_edits_an_attachment_and_each_run_reads_what_it_wrote() {
    let code = "const path = 'attachments/orders.csv';
        const text = await tools.file_read({ path });
        const rows = text.trim().split('\\n').slice(1).map((row) => row.split(','));
        const total = rows.reduce((sum, [, value]) => sum + Number(value), 0);
        await tools.file_write({ path, text: text + `TOTAL,${total}\\n` });
        await tools.files.read({ path: 'a' });
        await tools.file_edit({ path, old_text: 'id,total', new_text: 'id,amount' });
        return await tools.file_read({ path });";
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), ORDERS, "text/csv", "orders.csv").await;
    let run = tool_use(0, "t1", RUN_CODE, json!({ "code": code }));
    let provider = serve(vec![asks(&[run]), answer("Done.")]).await;
    let agent = Agent {
        mcp: Some(vec!["files".into()]),
        codemode: Some(CodeMode::default()),
        ..support::agent(LEAD)
    };
    let servers = vec![("files", McpServer::new(&mcp::serve().await))];
    let host = host(
        dir.path(),
        Arc::new(manifest(&provider.url, vec![("default", agent)], servers)),
    );

    let asked = asking("Add a total row.", vec![orders]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let after = "id,amount\nA1,10\nA2,20\nTOTAL,30\n";
    let told = last_said(provider.sent().last().unwrap()).to_owned();
    assert_eq!(told, format!("Script finished.\nReturned:\n{after}"));
    let moves = moves(&host).await;
    let last = moves.last().unwrap();
    assert_eq!(
        text(dir.path(), last, "attachments/orders.csv").await,
        after
    );
    assert_eq!(
        text(dir.path(), &moves[0], "attachments/orders.csv").await,
        "id,total\nA1,10\nA2,20\n"
    );
    let calls: Vec<(String, String)> = file_calls(&host)
        .await
        .into_iter()
        .map(|(id, name, _)| (id, name))
        .collect();
    assert_eq!(
        calls,
        [
            ("t1/1".into(), "file_read".into()),
            ("t1/2".into(), "file_write".into()),
            ("t1/4".into(), "file_edit".into()),
            ("t1/5".into(), "file_read".into()),
        ],
        "each file call is on the log once, though the script ran twice"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_finds_an_old_version_restores_it_and_sends_it() {
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), ORDERS, "text/csv", "orders.csv").await;
    let path = "attachments/orders.csv";
    let write = json!({"path": path, "text": "gone"});
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "file_write", write)]),
        asks(&[
            tool_use(0, "t2", "file_history", json!({ "path": path })),
            tool_use(1, "t3", "file_copy", json!({"from": path, "version": 1})),
            tool_use(
                2,
                "t4",
                "file_copy",
                json!({"from": "attachments", "to": "kept"}),
            ),
            tool_use(3, "t5", "file_delete", json!({ "path": path })),
            tool_use(
                4,
                "t6",
                "file_copy",
                json!({"from": "kept", "to": "./kept"}),
            ),
            tool_use(5, "t7", "file_send", json!({"path": "kept/orders.csv"})),
        ]),
        answer("Here it is."),
    ])
    .await;
    let agent = Agent {
        send_files: Some(true),
        ..support::agent(LEAD)
    };
    let host = host(dir.path(), agent_at(&provider.url, agent));

    let asked = asking("Undo that, and send it.", vec![orders]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    assert!(all_tools(&sent[0]).contains(&"file_send"));
    let said = results(&sent[2]["messages"][4]);
    let changes: Vec<&str> = said[0]
        .lines()
        .map(|l| l.split(": ").nth(1).unwrap())
        .collect();
    assert_eq!(changes, [format!("write {path}"), format!("add {path}")]);
    assert_eq!(
        said[1..],
        [
            format!("Restored {path} as it was at version 1."),
            "Copied attachments to kept.".into(),
            format!("Deleted {path}. It is still in version 4."),
            "give to, version, or both".into(),
            "Sent kept/orders.csv (text/csv, 21 bytes, 3 lines).".into(),
        ]
    );
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let file = events.iter().find_map(|event| match event {
        Event::CallClosed { call, body, .. } if call.kind == FILES => {
            let parts = body.as_ref()?.as_array()?;
            parts.iter().find(|part| part["type"] == "blob").cloned()
        }
        _ => None,
    });
    let file = file.expect("the log has the file sent");
    assert_eq!(
        (&file["name"], &file["mime"]),
        (&json!("orders.csv"), &json!("text/csv"))
    );
    let hash = file["hash"].as_str().unwrap();
    let kept = blobs(dir.path()).get(&owner().tenant, hash).await.unwrap();
    assert_eq!(kept.as_deref(), Some(ORDERS));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_copies_deletes_and_sends_and_each_run_sees_it() {
    let code = "const text = (path) => tools.file_read({ path });
        const missing = (path) => text(path).then(() => false, () => true);
        await tools.file_write({ path: 'd/a.txt', text: 'one' });
        await tools.file_copy({ from: 'attachments', to: 'd/old' });
        await tools.file_delete({ path: 'attachments/orders.csv' });
        await tools.file_copy({ from: 'd', to: 'e' });
        await tools.file_delete({ path: 'd' });
        await tools.files.read({ path: 'a' });
        await tools.file_send({ path: 'e/a.txt' });
        const gone = [await missing('attachments/orders.csv'), await missing('d/a.txt')];
        const old = await tools.file_read({ path: 'attachments/orders.csv', version: 1 });
        const left = await tools.file_list({ glob: '**' });
        const found = await tools.Grep({ pattern: 'one|^A2', '-i': true });
        return JSON.stringify([gone, old === await text('e/old/orders.csv'), left, found]);";
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), ORDERS, "text/csv", "orders.csv").await;
    let run = tool_use(0, "t1", RUN_CODE, json!({ "code": code }));
    let provider = serve(vec![asks(&[run]), answer("Done.")]).await;
    let agent = Agent {
        mcp: Some(vec!["files".into()]),
        codemode: Some(CodeMode::default()),
        send_files: Some(true),
        ..support::agent(LEAD)
    };
    let servers = vec![("files", McpServer::new(&mcp::serve().await))];
    let manifest = manifest(&provider.url, vec![("default", agent)], servers);
    let host = host(dir.path(), Arc::new(manifest));

    let asked = asking("Move them.", vec![orders]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let told = last_said(provider.sent().last().unwrap()).to_owned();
    let left = "e/a.txt (3 bytes, 1 line)\\ne/old/orders.csv (text/csv, 21 bytes, 3 lines)";
    let found = "e/a.txt:1:one\\ne/old/orders.csv:3:A2,20";
    let expected =
        format!("Script finished.\nReturned:\n[[true,true],true,\"{left}\",\"{found}\"]");
    assert_eq!(told, expected);
    let at = moves(&host).await.pop().unwrap();
    assert_eq!(text(dir.path(), &at, "e/a.txt").await, "one");
    assert_eq!(
        text(dir.path(), &at, "e/old/orders.csv").await.as_bytes(),
        ORDERS
    );
    let all = workspaces(dir.path());
    let owner = Caller::Person(all.person(&person(&owner())).await.unwrap());
    let kept = all
        .files_in(&owner, &at.id, "", Some("**"), None)
        .await
        .unwrap();
    let kept: Vec<String> = kept.into_iter().map(|(path, _)| path).collect();
    assert_eq!(kept, ["e/a.txt", "e/old/orders.csv"]);
}

/// An edit of `a.txt` as tool call `id`.
fn edits(id: &str, old: &str, new: &str) -> support::provider::Answer {
    let edit = json!({"path": "a.txt", "old_text": old, "new_text": new});
    asks(&[tool_use(0, id, "file_edit", edit)])
}

fn writes(id: &str, text: &str) -> support::provider::Answer {
    let write = json!({"path": "a.txt", "text": text});
    asks(&[tool_use(0, id, "file_write", write)])
}

/// Sends `text` to `branch` as request `id`, and waits for it.
async fn say_to(host: &Arc<Host>, branch: &str, id: &str, text: &str) {
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    let send = Action::Send(NewCall {
        id: id.into(),
        kind: BRANCH.into(),
        branch: branch.into(),
        body: json!({ "content": text }),
        ..Default::default()
    });
    host.act(SESSION, send).await.unwrap();
    assert_eq!(ended(&mut updates, id).await.0, Outcome::Ok);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_and_a_fork_have_the_files_of_their_point_and_leave_the_others() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![
        writes("t1", "one"),
        answer("Written."),
        edits("t2", "one", "two"),
        answer("Edited."),
        edits("t3", "one", "three"),
        answer("Edited."),
        edits("t4", "one", "four"),
        answer("Edited."),
        edits("t5", "three", "five"),
        answer("Edited."),
    ])
    .await;
    let host = host(dir.path(), agent_at(&provider.url, support::agent(LEAD)));
    let mut updates = turn_in(&host, SESSION, "default", json!("Write.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let main = host.branch(SESSION, &"main".into()).await.unwrap();
    let point = main.unwrap().tip;
    say_to(&host, "main", "two", "Edit.").await;
    let first = moves(&host).await;
    assert_eq!(first[0].id, first[1].id, "one path, one workspace");

    let fork = Action::Fork(Fork {
        branch: "other".into(),
        tip: point.clone(),
        worker: "default".into(),
    });
    host.act(SESSION, fork).await.unwrap();
    let reset = Action::Reset(Reset {
        branch: "main".into(),
        tip: point,
    });
    host.act(SESSION, reset).await.unwrap();
    say_to(&host, "main", "three", "Edit.").await;
    let three = moves(&host).await.pop().unwrap();
    say_to(&host, "other", "four", "Edit.").await;
    say_to(&host, "main", "five", "Edit.").await;
    let five = moves(&host).await.pop().unwrap();

    assert_ne!(three.id, first[1].id, "the reset path has its own");
    assert_eq!(five.id, three.id, "and goes on with it");
    let text = async |at| text(dir.path(), at, "a.txt").await;
    assert_eq!(text(&first[1]).await, "two");
    assert_eq!(text(&three).await, "three");
    assert_eq!(text(&five).await, "five");
    let tip = host.branch(SESSION, &"other".into()).await.unwrap();
    let path = host.path(SESSION, &tip.unwrap().tip.unwrap()).await;
    let other = substructure_agent::fold(&path.unwrap()).unwrap().unwrap();
    let other = other.workspace.unwrap();
    assert!(other.id != three.id && other.id != first[1].id);
    assert_eq!(text(&other).await, "four");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_works_on_its_callers_files() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![
        writes("t1", "one"),
        delegates("helper", "Edit a.txt."),
        edits("t3", "one", "two"),
        answer("Edited."),
        edits("t4", "two", "three"),
        answer("Done."),
        edits("t5", "three", "four"),
        answer("Done."),
    ])
    .await;
    let helper = Subagent {
        name: "helper".into(),
        description: "Edits files.".into(),
        agent: Some("helper".into()),
        config: None,
    };
    let lead = Agent {
        subagents: Some(vec![helper]),
        ..support::agent(LEAD)
    };
    let agents = vec![("default", lead), ("helper", support::agent(LEAD))];
    let catalog = Arc::new(manifest(&provider.url, agents, vec![]));
    let host = host(dir.path(), catalog);

    let mut updates = turn_in(&host, SESSION, "default", json!("Write, then edit.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    say_to(&host, "main", "again", "Edit.").await;
    let moves = moves(&host).await;
    assert!(moves.iter().all(|at| at.id == moves[0].id), "{moves:?}");
    let last = moves.last().unwrap();
    assert_eq!(text(dir.path(), last, "a.txt").await, "four");
    let versions: Vec<u64> = moves.iter().map(|at| at.version).collect();
    assert_eq!(versions, [1, 2, 3, 4]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persons_edit_is_what_the_model_reads_next() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![
        writes("t1", "one"),
        answer("Written."),
        asks(&[tool_use(0, "t2", "file_read", json!({"path": "a.txt"}))]),
        answer("Read."),
    ])
    .await;
    let host = host(dir.path(), agent_at(&provider.url, support::agent(LEAD)));
    let mut updates = turn_in(&host, SESSION, "default", json!("Write.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let at = moves(&host).await.pop().unwrap();
    let all = workspaces(dir.path());
    let alex = Caller::Person(all.person(&person(&owner())).await.unwrap());
    let edit = Change::Write {
        path: "a.txt".into(),
        bytes: b"theirs".into(),
        mime: None,
        if_version: Some(at.version),
    };
    let edited = all.change(&alex, &at.id, edit, Metadata::default(), None);
    edited.await.unwrap();

    say_to(&host, "main", "two", "Read it.").await;

    assert_eq!(last_said(provider.sent().last().unwrap()), "theirs");
    let now = moves(&host).await.pop().unwrap();
    assert_eq!((now.id, now.version), (at.id, 2), "in the same workspace");
}
