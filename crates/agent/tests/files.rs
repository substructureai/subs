mod support;

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use substructure::{BRANCH, Event, Node, Outcome, Position};
use substructure_agent::{Agent, CodeMode, FILES, Manifest, McpServer, RUN_CODE, TenantBlobs};
use substructure_files::Files;
use substructure_host::Host;
use support::host::*;
use support::provider::serve;
use support::{FILE_TOOLS, LEAD, all_tools, last_said, manifest, mcp};
use tempfile::tempdir;

const ORDERS: &[u8] = b"id,total\nA1,10\nA2,20\n";

/// `agent` as agent `default`, on Anthropic block `claude` at `url`.
fn agent_at(url: &str, agent: Agent) -> Arc<Manifest> {
    Arc::new(manifest(url, vec![("default", agent)], vec![]))
}

/// The files in `dir`'s blobs.
fn files(dir: &Path) -> Files<TenantBlobs> {
    Files::new(TenantBlobs {
        blobs: blobs(dir),
        tenant: owner().tenant,
    })
}

/// Each root the branch's config nodes set, in order.
async fn roots(host: &Host) -> Vec<String> {
    let branch = host.branch(SESSION, &"main".into()).await.unwrap();
    let path: Vec<Node> = host
        .path(SESSION, &branch.unwrap().tip.unwrap())
        .await
        .unwrap();
    let roots = path
        .iter()
        .filter_map(|node| node.body["config"]["files"].as_str());
    roots.map(str::to_owned).collect()
}

/// `path`'s text at `root`.
async fn text(files: &Files<TenantBlobs>, root: &str, path: &str) -> String {
    let (_, bytes) = files.read(Some(root), path).await.unwrap();
    String::from_utf8(bytes).unwrap()
}

/// The text of each tool result of `message`, in order.
fn results(message: &Value) -> Vec<String> {
    let results = message["content"].as_array().unwrap().iter();
    let text = |result: &Value| result["content"][0]["text"].as_str().unwrap().to_owned();
    results.map(text).collect()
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
    let roots = roots(&host).await;
    assert_eq!(roots.len(), 2, "one change each to add and to edit");
    let files = files(dir.path());
    assert_eq!(
        text(&files, &roots[0], path).await,
        "id,total\nA1,10\nA2,20\n"
    );
    assert_eq!(
        text(&files, &roots[1], path).await,
        "id,total\nA1,10\nA2,25\n"
    );
    assert_eq!(
        config_of(&host, SESSION).await.files.as_ref(),
        Some(&roots[1])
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
    assert_eq!(
        results(&sent[2]["messages"][4]),
        [
            "out/",
            "out/summary.md (16 bytes, 2 lines)",
            "old_text is not in out/summary.md. It must match the file exactly, spaces and line \
             breaks included.",
            "old_text is in out/summary.md 2 times. Give more of the text around it, or set \
             replace_all.",
            "nope.txt does not exist",
        ]
    );
    let outcomes: Vec<Outcome> = file_calls(&host).await.into_iter().map(|c| c.2).collect();
    use Outcome::{Error, Ok};
    assert_eq!(outcomes, [Ok, Ok, Ok, Error, Error, Error]);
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
    let roots = roots(&host).await;
    let files = files(dir.path());
    assert_eq!(
        text(&files, &roots[0], "inbox/today/notes.txt").await,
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
    let roots = roots(&host).await;
    let files = files(dir.path());
    let last = roots.last().unwrap();
    assert_eq!(text(&files, last, "attachments/orders.csv").await, after);
    assert_eq!(
        text(&files, &roots[0], "attachments/orders.csv").await,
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
