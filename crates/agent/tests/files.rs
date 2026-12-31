mod support;

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use substructure::{Action, BRANCH, Event, Fork, NewCall, Outcome, Position, Reset};
use substructure_agent::{
    Agent, CodeMode, FILES, Input, Manifest, Profile, RUN_CODE, Subagent, person,
};
use substructure_host::Host;
use substructure_volumes::{Caller, MAIN};
use support::host::*;
use support::provider::{Answer, refs, serve};
use support::{FILE_TOOLS, LEAD, all_tools, last_said, manifest, masked, results};
use tempfile::tempdir;

const ORDERS: &[u8] = b"id,total\nA1,10\nA2,20\n";

/// `agent` as agent `default`, on Anthropic block `claude` at `url`.
fn agent_at(url: &str, agent: Agent) -> Arc<Manifest> {
    Arc::new(manifest(url, vec![("default", agent)], vec![]))
}

/// The text of `path` in the session's own files at `at`, as its owner
/// reads it.
async fn text(dir: &Path, at: &str, path: &str) -> Result<String, String> {
    let all = volumes(dir);
    let owner = Caller::Person(all.person(&person(&owner())).await.unwrap());
    let own = all.list(&owner, Default::default()).await.unwrap();
    let own = own.iter().find(|volume| volume.name == SESSION).unwrap();
    let read = all.read(&owner, &own.id, at, path).await;
    let read = read.map_err(|error| error.to_string())?;
    Ok(String::from_utf8(read.bytes).unwrap())
}

/// The calls of the file tools on the log: each one's tool call id, if it
/// answers one, name and outcome.
async fn file_calls(host: &Host) -> Vec<(String, String, Outcome)> {
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let mut calls = Vec::new();
    for event in &events {
        if let Event::CallOpened { call, body, .. } = event
            && body["server"] == FILES
        {
            let closed = events.iter().find_map(|event| match event {
                Event::CallClosed {
                    call: done,
                    outcome,
                    ..
                } if done.id == call.id => Some(*outcome),
                _ => None,
            });
            let id = body["tool_call_id"].as_str().unwrap_or_default().to_owned();
            let name = body["name"].as_str().unwrap().to_owned();
            calls.push((id, name, closed.unwrap()));
        }
    }
    calls
}

fn edits(id: &str, at: &str, old: &str, new: &str) -> Answer {
    let edits = json!([{"path": "a.txt", "old_text": old, "new_text": new}]);
    let edit = json!({"ref": at, "edits": edits});
    asks(&[tool_use(0, id, "file_edit", edit)])
}

fn writes(id: &str, text: &str) -> Answer {
    let write = json!({"ref": MAIN, "files": [{"path": "a.txt", "text": text}]});
    asks(&[tool_use(0, id, "file_write", write)])
}

fn reads(id: &str, at: &str) -> Answer {
    let read = json!({"ref": at, "path": "a.txt"});
    asks(&[tool_use(0, id, "file_read", read)])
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
async fn a_model_edits_an_attachment_at_its_ref_and_the_old_one_is_kept() {
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), ORDERS, "text/csv", "orders.csv").await;
    let path = "attachments/orders.csv";
    let edits = json!([{"path": path, "old_text": "A2,20", "new_text": "A2,25"}]);
    let edit = json!({"ref": "$REF", "edits": edits});
    let read = json!({"ref": "$REF", "path": path});
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "file_edit", edit)]),
        asks(&[tool_use(0, "t2", "file_read", read)]),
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
    let note = content[2]["text"].as_str().unwrap();
    let wanted = "The file above is attachments/orders.csv, at ref REF.";
    assert_eq!(masked(note), wanted);
    let edited = &results(&sent[1]["messages"][2])[0];
    let wanted =
        r#"{"changed":["attachments/orders.csv (text/csv, 21 bytes, 3 lines)"],"ref":"REF"}"#;
    assert_eq!(masked(edited), wanted);
    let after = "id,total\nA1,10\nA2,25\n";
    assert_eq!(results(&sent[2]["messages"][4]), [after]);

    let refs = refs(&sent[2].to_string());
    let [first, second] = &refs[..] else {
        panic!("one for the attachment and one for the edit: {refs:?}")
    };
    let text = async |at: &str| text(dir.path(), at, path).await;
    assert_eq!(text(first).await.unwrap().as_bytes(), ORDERS);
    assert_eq!(text(second).await.unwrap(), after);
    assert!(text(MAIN).await.is_err(), "main is as it was");
    let calls = file_calls(&host).await;
    let calls: Vec<_> = calls.iter().map(|(id, name, _)| (&**id, &**name)).collect();
    let wanted = [("", "file_save"), ("t1", "file_edit"), ("t2", "file_read")];
    assert_eq!(calls, wanted);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_waits_for_its_files_and_its_config_goes_on_the_path_once() {
    let dir = tempdir().unwrap();
    let one = attach(dir.path(), b"one", "text/plain", "a.txt").await;
    let two = attach(dir.path(), b"two", "text/plain", "a.txt").await;
    let provider = serve(vec![answer("Seen."), answer("Seen.")]).await;
    let agent = Agent {
        attachments_dir: Some("inbox/today".into()),
        ..support::agent(LEAD)
    };
    let host = host(dir.path(), agent_at(&provider.url, agent));

    let mut updates = turn_in(&host, SESSION, "default", asking("See.", vec![one, two])).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    say_to(&host, "main", "next", "And?").await;

    let said = masked(last_said(&provider.sent()[0]));
    assert_eq!(said, "The file above is inbox/today/a-2.txt, at ref REF.");
    let at = &refs(&provider.sent()[0].to_string())[0];
    assert_eq!(
        text(dir.path(), at, "inbox/today/a.txt").await.unwrap(),
        "one"
    );
    assert_eq!(
        text(dir.path(), at, "inbox/today/a-2.txt").await.unwrap(),
        "two"
    );
    assert_eq!(configs(&host, SESSION).await.len(), 1);
    assert_eq!(path(&host, SESSION).await.len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_call_says_why_and_a_ref_is_always_given() {
    let dir = tempdir().unwrap();
    let write = json!({"ref": MAIN, "files": [{"path": "a.txt", "text": "one\n"}]});
    let edit = json!([{"path": "a.txt", "old_text": "two", "new_text": "x"}]);
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "file_write", write)]),
        asks(&[
            tool_use(0, "t2", "file_edit", json!({"ref": "$REF", "edits": edit})),
            tool_use(1, "t3", "file_read", json!({"path": "a.txt"})),
            tool_use(
                2,
                "t4",
                "file_read",
                json!({"ref": "00000000", "path": "a.txt"}),
            ),
            tool_use(
                3,
                "t5",
                "file_list",
                json!({"ref": MAIN, "volume": "beans"}),
            ),
        ]),
        answer("No."),
    ])
    .await;
    let host = host(dir.path(), agent_at(&provider.url, support::agent(LEAD)));

    let mut updates = turn_in(&host, SESSION, "default", json!("Write.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let message = provider.sent()[2]["messages"][4].clone();
    let mut said = results(&message);
    said.sort();
    let wanted = [
        "file_read's arguments are wrong: \"ref\" is a required property",
        "no volume is named beans. Leave volume out for your own files.",
        "old_text is not in a.txt. It must match the file exactly, spaces and line breaks \
         included. Nothing was changed.",
        "your files has no snapshot or branch \"00000000\". Its branches: main.",
    ];
    assert_eq!(said, wanted);
    let content = message["content"].as_array().unwrap();
    assert!(content.iter().all(|result| result["is_error"] == true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_passes_refs_in_variables_and_each_call_runs_once() {
    let code = "const path = 'attachments/orders.csv';
        const { files } = tools;
        const text = await files.file_read({ ref: '$REF', path });
        const total = text.trim().split('\\n').slice(1)
            .reduce((sum, row) => sum + Number(row.split(',')[1]), 0);
        const wrote = await files.file_write({
            ref: '$REF', files: [{ path, text: text + `TOTAL,${total}\\n` }],
        });
        const edited = await files.file_edit({
            ref: wrote.ref, edits: [{ path, old_text: 'id,total', new_text: 'id,amount' }],
        });
        const sent = await files.file_send({ ref: edited.ref, path });
        return [sent, await files.file_read({ ref: edited.ref, path })].join('\\n');";
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), ORDERS, "text/csv", "orders.csv").await;
    let run = tool_use(0, "t1", RUN_CODE, json!({ "code": code }));
    let provider = serve(vec![asks(&[run]), answer("Done.")]).await;
    let agent = Agent {
        codemode: Some(CodeMode::default()),
        send_files: Some(true),
        ..support::agent(LEAD)
    };
    let host = host(dir.path(), agent_at(&provider.url, agent));

    let asked = asking("Add a total row.", vec![orders]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let after = "id,amount\nA1,10\nA2,20\nTOTAL,30\n";
    let sent = "Sent attachments/orders.csv (text/csv, 31 bytes, 4 lines).";
    let told = last_said(provider.sent().last().unwrap()).to_owned();
    assert_eq!(
        told,
        format!("Script finished.\nReturned:\n{sent}\n{after}")
    );
    let calls = file_calls(&host).await;
    let calls: Vec<_> = calls.iter().map(|(id, name, _)| (&**id, &**name)).collect();
    let wanted = [
        ("", "file_save"),
        ("t1/1", "file_read"),
        ("t1/2", "file_write"),
        ("t1/3", "file_edit"),
        ("t1/4", "file_send"),
        ("t1/5", "file_read"),
    ];
    assert_eq!(calls, wanted);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_script_result_is_saved_and_the_script_makes_no_call_again() {
    let code = "await tools.files.file_list({ ref: 'main' }); return 'line\\n'.repeat(1000);";
    let dir = tempdir().unwrap();
    let run = tool_use(0, "t1", RUN_CODE, json!({ "code": code }));
    let provider = serve(vec![asks(&[run]), answer("Done.")]).await;
    let agent = Agent {
        codemode: Some(CodeMode::default()),
        max_result_in_context: Some(100),
        ..support::agent(LEAD)
    };
    let host = host(dir.path(), agent_at(&provider.url, agent));

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    let told = masked(last_said(&sent[1]));
    let wanted = "results/run_code.txt (text/plain, 5027 bytes, 1002 lines), at ref REF, is not \
                  shown. Read it with file_read.";
    assert_eq!(told, wanted);
    let at = &refs(last_said(&sent[1]))[0];
    let kept = text(dir.path(), at, "results/run_code.txt").await.unwrap();
    assert!(kept.starts_with("Script finished.\nReturned:\nline\n"));
    assert_eq!(
        file_calls(&host).await.len(),
        2,
        "the script's, and the save"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_restores_an_old_file_and_sends_it() {
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), ORDERS, "text/csv", "orders.csv").await;
    let path = "attachments/orders.csv";
    let write = json!({"ref": "$REF", "files": [{"path": path, "text": "gone"}]});
    let history = json!({"ref": "$REF", "path": path});
    let copy = json!({"ref": "$REF", "from": path, "from_ref": "$REF1"});
    let send = json!({"ref": "$REF", "path": path});
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "file_write", write)]),
        asks(&[tool_use(0, "t2", "file_history", history)]),
        asks(&[tool_use(0, "t3", "file_copy", copy)]),
        asks(&[tool_use(0, "t4", "file_send", send)]),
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
    let said = &results(&sent[2]["messages"][4])[0];
    let changes: Vec<&str> = said
        .lines()
        .map(|l| l.split(": ").nth(1).unwrap())
        .collect();
    assert_eq!(changes, [format!("write {path}"), format!("write {path}")]);
    let result = &sent[4]["messages"][8]["content"][0]["content"];
    let wanted = "Sent attachments/orders.csv (text/csv, 21 bytes, 3 lines).";
    assert_eq!(*result, json!([{"type": "text", "text": wanted}]));
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let file = events.iter().find_map(|event| match event {
        Event::CallClosed {
            body: Some(body), ..
        } => {
            let mut parts = body.as_array()?.iter();
            parts.find(|part| part["type"] == "blob").cloned()
        }
        _ => None,
    });
    let file = file.expect("the log has the file sent");
    assert_eq!(
        (&file["name"], &file["mime"], &file["shown"]),
        (&json!("orders.csv"), &json!("text/csv"), &json!(false))
    );
    let hash = file["hash"].as_str().unwrap();
    let kept = blobs(dir.path()).get(&owner().tenant, hash).await.unwrap();
    assert_eq!(kept.as_deref(), Some(ORDERS));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_and_a_fork_go_on_from_the_ref_their_path_has() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![
        writes("t1", "one"),
        answer("Written."),
        edits("t2", "$REF", "one", "two"),
        answer("Edited."),
        edits("t3", "$REF", "one", "three"),
        reads("t4", "$REF"),
        answer("Edited."),
        edits("t5", "$REF", "one", "four"),
        reads("t6", "$REF"),
        answer("Edited."),
    ])
    .await;
    let host = host(dir.path(), agent_at(&provider.url, support::agent(LEAD)));
    let mut updates = turn_in(&host, SESSION, "default", json!("Write.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let main = host.branch(SESSION, &"main".into()).await.unwrap();
    let point = main.unwrap().tip;
    say_to(&host, "main", "two", "Edit.").await;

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
    let three = provider.sent().pop().unwrap();
    say_to(&host, "other", "four", "Edit.").await;
    let four = provider.sent().pop().unwrap();

    assert_eq!(last_said(&three), "three");
    assert_eq!(last_said(&four), "four");
    let (three, four) = (refs(&three.to_string()), refs(&four.to_string()));
    assert_eq!(three[0], four[0], "both from the one before");
    assert_ne!(three[1], four[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_works_from_the_ref_in_its_task_and_answers_with_its_own() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![
        writes("t1", "one"),
        delegates("helper", "Edit a.txt at ref $REF."),
        edits("t3", "$REF", "one", "two"),
        answer("It is at ref $REF."),
        reads("t4", "$REF"),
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
    assert_eq!(last_said(provider.sent().last().unwrap()), "two");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_gets_a_big_file_whole_or_in_parts_but_never_cut() {
    let code = "const { files } = tools;
        const row = 'x'.repeat(99) + '\\n';
        const { ref } = await files.file_write({
            ref: 'main',
            files: [
                { path: 'big.txt', text: row.repeat(15000) },
                { path: 'in/a.txt', text: row.repeat(6000) },
                { path: 'in/b.txt', text: row.repeat(6000) },
            ],
        });
        const said = [];
        for (const get of [
            () => files.file_read({ ref, path: 'big.txt' }),
            () => files.file_diff({ from: 'main', to: ref, path: 'in' }),
        ]) {
            try { await get(); } catch (error) { said.push(error.message); }
        }
        const half = await files.file_read({ ref, path: 'big.txt', limit: 7500 });
        return [...said, half.length].join('\\n');";
    let dir = tempdir().unwrap();
    let run = tool_use(0, "t1", RUN_CODE, json!({ "code": code }));
    let provider = serve(vec![asks(&[run]), answer("Done.")]).await;
    let agent = Agent {
        codemode: Some(CodeMode::default()),
        ..support::agent(LEAD)
    };
    let host = host(dir.path(), agent_at(&provider.url, agent));

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let told = last_said(provider.sent().last().unwrap()).to_owned();
    let wanted = [
        "big.txt is 1500000 bytes, and a script reads at most",
        "2 files differ: in/a.txt, in/b.txt",
        "\n750000",
    ];
    for wanted in wanted {
        assert!(told.contains(wanted), "{wanted} is not in: {told}");
    }
}

const PICTURE: (&[u8], &str, &str) = (b"\x89PNG\r\n\x1a\n", "image/png", "cat.png");

/// Asks about an attached `file`, its bytes, type and name, with a model
/// that takes `inputs`, in code mode or not, and gives the model's next
/// request once it has read the file, by `asked`.
async fn looked(
    file: (&[u8], &str, &str),
    inputs: Vec<Input>,
    codemode: bool,
    asked: Answer,
) -> Value {
    let provider = serve(vec![asked, answer("Done.")]).await;
    let dir = tempdir().unwrap();
    let agent = Agent {
        codemode: codemode.then(CodeMode::default),
        ..support::agent(LEAD)
    };
    let mut manifest = manifest(&provider.url, vec![("default", agent)], vec![]);
    let profile = Profile {
        inputs: Some(inputs),
        ..Profile::default()
    };
    let claude = manifest.llms.get_mut("claude").unwrap();
    claude.models.insert(LEAD.into(), profile);
    let host = host(dir.path(), Arc::new(manifest));
    let file = attach(dir.path(), file.0, file.1, file.2).await;
    let asked = asking("Look.", vec![file]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let calls = file_calls(&host).await;
    let saves = calls.iter().filter(|(_, name, _)| name == "file_save");
    assert_eq!(saves.count(), 1);
    let messages = provider.sent()[1]["messages"].take();
    messages.as_array().unwrap().last().unwrap()["content"][0].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_takes_no_images_is_told_so_when_it_reads_one() {
    let picture = json!({"ref": "$REF", "path": "attachments/cat.png"});
    let read = asks(&[tool_use(0, "t1", "file_read", picture)]);
    let result = looked(PICTURE, vec![Input::Text], false, read).await;
    assert_eq!(result["is_error"], true);
    let why = "Cannot read attachments/cat.png: this model does not support image input. Inform \
               the user.";
    assert_eq!(result["content"][0]["text"], why);

    let code = "return await tools.files.file_read({ ref: '$REF', path: 'attachments/cat.png' });";
    let run = asks(&[tool_use(0, "t1", RUN_CODE, json!({ "code": code }))]);
    let result = looked(PICTURE, vec![Input::Text], true, run).await;
    assert_eq!(result["is_error"], true);
    assert!(result.to_string().contains(why), "{result}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_sees_a_picture_its_script_returns() {
    let code =
        "const picture = await tools.files.file_read({ ref: '$REF', path: 'attachments/cat.png' });
        return { kind: picture.mime, picture };";
    let run = asks(&[tool_use(0, "t1", RUN_CODE, json!({ "code": code }))]);
    let result = looked(PICTURE, vec![Input::Text, Input::Image], true, run).await;
    let content = result["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{result}");
    let said = content[0]["text"].as_str().unwrap();
    assert!(said.contains(r#""kind":"image/png""#), "{said}");
    assert_eq!(content[1]["source"]["data"], "iVBORw0KGgo=");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_reads_a_pdf_only_if_it_takes_pdfs() {
    let spec = (&b"%PDF-1.7\xff"[..], "application/pdf", "spec.pdf");
    let read = || {
        let read = json!({"ref": "$REF", "path": "attachments/spec.pdf"});
        asks(&[tool_use(0, "t1", "file_read", read)])
    };

    let result = looked(spec, vec![Input::Text, Input::Pdf], false, read()).await;
    let document = &result["content"][0];
    assert_eq!(document["type"], "document", "{result}");
    assert_eq!(document["source"]["media_type"], "application/pdf");

    let result = looked(spec, vec![Input::Text, Input::Image], false, read()).await;
    assert_eq!(result["is_error"], true);
    let why = "Cannot read attachments/spec.pdf: this model does not support PDF input. Inform \
               the user.";
    assert_eq!(result["content"][0]["text"], why);
}
