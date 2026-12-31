mod support;

use std::path::Path;
use std::sync::Arc;

use axum::{Extension, Router};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use serde_json::{Value, json};
use substructure::{BRANCH, Event, Outcome, Position};
use substructure_agent::{Agent, Manifest, McpServer, Toolset, Volume, Worker, executors, person};
use substructure_host::{Caller, Executor, Host, Owner};
use support::host::*;
use support::provider::{Answer, refs, serve};
use support::volumes::shops;
use support::{LEAD, listen, manifest, mcp};
use tempfile::tempdir;

const SESSION_OF: &str = "toolset:tenant:docs:alex";

/// Toolset `docs` of server `fs` and volume `shop`, and `docs_admin` with the
/// destructive tools of `fs` too.
async fn docs(agents: Vec<(&str, Agent)>, url: &str) -> Manifest {
    let server = McpServer {
        description: Some("The documents.".into()),
        ..McpServer::new(&mcp::serve().await)
    };
    let mut manifest = manifest(url, agents, vec![("fs", server)]);
    let volume = Volume {
        description: Some("The shop's code.".into()),
        ..Volume::new(&shops().await)
    };
    manifest.volumes.insert("other".into(), volume.clone());
    manifest.volumes.insert("shop".into(), volume);
    let docs = Toolset {
        description: Some("Look here before you answer.".into()),
        mcp: vec!["fs".into()],
        volumes: vec!["shop".into()],
        sessions: vec![],
        allow_destructive: false,
    };
    let admin = Toolset {
        allow_destructive: true,
        ..docs.clone()
    };
    manifest.toolsets.insert("docs".into(), docs);
    manifest.toolsets.insert("docs_admin".into(), admin);
    manifest
}

/// A host in `dir`, and the URL its toolsets are at, every request `caller`'s.
async fn mounted(dir: &Path, catalog: Manifest, caller: Caller) -> (Arc<Host>, String) {
    let worker = |toolbox| Arc::new(Worker(toolbox)) as Arc<dyn Executor>;
    let (blobs, volumes) = (blobs(dir), volumes(dir));
    let max = MAX_TEXT_PART;
    let executors = executors(
        Arc::new(catalog),
        blobs,
        volumes,
        max,
        MAX_BLOB,
        None,
        worker,
    );
    let executors = executors.unwrap();
    let toolsets = executors.toolsets();
    let host = Host::start(dir.join("sessions.db"), executors).unwrap();
    let app: Router = toolsets.router(host.clone(), false);
    let url = listen(app.layer(Extension(caller))).await;
    (host, format!("{url}/toolsets"))
}

async fn connect(url: String) -> RunningService<RoleClient, ()> {
    let transport = StreamableHttpClientTransport::from_uri(url);
    ().serve(transport).await.unwrap()
}

fn asked(name: &str, arguments: Value) -> CallToolRequestParams {
    let mut asked = CallToolRequestParams::new(name.to_owned());
    asked.arguments = arguments.as_object().cloned();
    asked
}

fn said(result: &CallToolResult) -> &str {
    let ContentBlock::Text(text) = &result.content[0] else {
        panic!("not text: {result:?}");
    };
    &text.text
}

async fn names(client: &RunningService<RoleClient, ()>) -> Vec<String> {
    let tools = client.list_all_tools().await.unwrap();
    tools.iter().map(|tool| tool.name.to_string()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_toolset_has_its_servers_tools_that_are_not_destructive_and_reads_its_volumes() {
    let dir = tempdir().unwrap();
    let catalog = docs(vec![], "http://unused").await;
    let (_, url) = mounted(dir.path(), catalog, Caller::Owner(owner())).await;
    let (some, all) = (
        connect(format!("{url}/docs/mcp")).await,
        connect(format!("{url}/docs_admin/mcp")).await,
    );

    let reading = [
        "file_list",
        "file_read",
        "Grep",
        "file_history",
        "file_diff",
    ];
    assert_eq!(names(&some).await, [&["fs_ls"], &reading[..]].concat());
    assert_eq!(
        names(&all).await,
        [&["fs_ls", "fs_read"], &reading[..]].concat()
    );
    let info = some.peer_info().unwrap();
    assert_eq!(
        info.instructions.as_deref(),
        Some(
            "Look here before you answer.\n\nfs: The documents.\n\nVolumes of files, read with the file tools at a ref: a branch, \
             tag or commit, such as main:\n  - shop: The shop's code."
        )
    );
    let refused = some.call_tool(asked("fs_read", json!({"path": "a"}))).await;
    let edits = json!({"volume": "shop", "ref": "main", "paths": ["README.md"]});
    let edited = all.call_tool(asked("file_delete", edits)).await;
    assert!(refused.is_err() && edited.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_comes_back_as_the_server_gave_it_and_is_on_the_owners_log() {
    let dir = tempdir().unwrap();
    let catalog = docs(vec![], "http://unused").await;
    let (host, url) = mounted(dir.path(), catalog, Caller::Owner(owner())).await;
    let client = connect(format!("{url}/docs_admin/mcp")).await;
    let read = async |path| {
        let read = client
            .call_tool(asked("fs_read", json!({"path": path})))
            .await;
        read.unwrap()
    };

    let (all, big, missing, locked) =
        tokio::join!(read("all"), read("big"), read("missing"), read("locked"));

    let all = serde_json::to_value(&all.content).unwrap();
    assert_eq!(all[0], json!({"type": "text", "text": "contents of all"}));
    let png = json!({"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"});
    assert_eq!(all[1], png);
    assert_eq!(all[2]["type"], "audio");
    let notes = json!({"uri": "notes.txt", "mimeType": "text/plain", "text": "one\ntwo\n"});
    assert_eq!(all[3]["resource"], notes);
    assert_eq!(said(&big), mcp::big());
    assert_eq!(
        (missing.is_error, said(&missing)),
        (Some(true), "no such file")
    );
    assert_eq!(locked.is_error, Some(true));

    let session = SESSION_OF.replace("docs", "docs_admin");
    assert_eq!(host.owner(&session).await.unwrap(), Some(owner()));
    let events = host.events(&session, 0, Position::MAX, None).await.unwrap();
    let mut paths: Vec<&Value> = Vec::new();
    for event in &events {
        if let Event::CallOpened { call, body, .. } = event {
            assert_eq!(call.kind, "mcp");
            assert_eq!(
                (&body["toolset"], &body["server"]),
                (&json!("docs_admin"), &json!("fs"))
            );
            paths.push(&body["arguments"]["path"]);
        }
    }
    paths.sort_by_key(|path| path.to_string());
    assert_eq!(paths, ["all", "big", "locked", "missing"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_toolset_reads_only_the_volumes_it_names_and_each_call_says_which() {
    let dir = tempdir().unwrap();
    let catalog = docs(vec![], "http://unused").await;
    let (_, url) = mounted(dir.path(), catalog, Caller::Owner(owner())).await;
    let client = connect(format!("{url}/docs/mcp")).await;
    let read = async |volume: Value| {
        let mut arguments = json!({"ref": "feat/new", "path": "README.md"});
        if !volume.is_null() {
            arguments["volume"] = volume;
        }
        client
            .call_tool(asked("file_read", arguments))
            .await
            .unwrap()
    };

    let shop = read(json!("shop")).await;
    let (other, none, empty) = (
        read(json!("other")).await,
        read(json!(null)).await,
        read(json!("")).await,
    );

    assert_eq!((shop.is_error, said(&shop)), (Some(false), "# New\n"));
    for refused in [&other, &none, &empty] {
        assert_eq!(refused.is_error, Some(true));
        assert!(said(refused).contains("volume") || said(refused).contains("shop"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_client_leaves_is_cancelled() {
    let dir = tempdir().unwrap();
    let catalog = docs(vec![], "http://unused").await;
    let (host, url) = mounted(dir.path(), catalog, Caller::Owner(owner())).await;
    let post = reqwest::Client::new()
        .post(format!("{url}/docs_admin/mcp"))
        .header("accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "fs_read", "arguments": {"path": "never"}},
        }));
    let session = SESSION_OF.replace("docs", "docs_admin");
    host.own(&session, &owner()).await.unwrap();
    let mut updates = host.subscribe(&session, 0).await.unwrap();

    let asking = tokio::spawn(async move { post.send().await.unwrap().text().await });
    let dispatched = |event| matches!(event, Event::CallDispatched { .. }).then_some(());
    until(&mut updates, dispatched).await;
    asking.abort();

    assert_eq!(closed(&mut updates, "mcp").await.0, Outcome::Cancelled);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_names_the_owner_and_a_web_page_reaches_no_toolset_with_no_key() {
    let dir = tempdir().unwrap();
    let catalog = docs(vec![], "http://unused").await;
    let (_, url) = mounted(dir.path(), catalog, Caller::Tenant("tenant".into())).await;
    let http = reqwest::Client::new();
    let status = async |path: &str, host: Option<&str>| {
        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let mut post = http.post(format!("{url}/{path}")).json(&list);
        post = post.header("accept", "application/json, text/event-stream");
        if let Some(host) = host {
            post = post.header("host", host);
        }
        post.send().await.unwrap().status().as_u16()
    };

    assert_eq!(status("docs/mcp?owner=alex", None).await, 200);
    assert_eq!(status("docs/mcp", None).await, 400);
    assert_eq!(status("nope/mcp?owner=alex", None).await, 404);
    assert_eq!(
        status("docs/mcp?owner=alex", Some("evil.example")).await,
        403
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_has_its_toolsets_tools_and_volumes() {
    let dir = tempdir().unwrap();
    let read = json!({"volume": "shop", "ref": "main", "path": "README.md"});
    let provider = serve(vec![
        asks(&[tool_use(0, "t0", "file_read", read)]),
        answer("Done."),
        answer("Done."),
    ])
    .await;
    let using = |toolset: &str| Agent {
        toolsets: Some(vec![toolset.into()]),
        ..support::agent(LEAD)
    };
    let agents = vec![("some", using("docs")), ("all", using("docs_admin"))];
    let host = host(dir.path(), Arc::new(docs(agents, &provider.url).await));

    for agent in ["some", "all"] {
        let mut updates = turn_in(&host, agent, agent, json!("Look.")).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }

    let sent = provider.sent();
    let has = |at: usize, name: &str| {
        let tools = sent[at]["tools"].as_array().unwrap();
        tools.iter().any(|tool| tool["name"] == name)
    };
    assert!(has(0, "ls") && !has(0, "read"));
    assert!(has(2, "ls") && has(2, "read"));
    assert!(
        sent[0]["system"]
            .to_string()
            .contains("- shop: The shop's code.")
    );
    assert_eq!(support::last_said(&sent[1]), "# Shop\n");
}

/// A host whose bot, of owner `bot`, answered one question in session
/// `talk`, and the URL of a toolset that reads its sessions, which agent
/// `checker` has.
async fn talk(dir: &Path) -> (Arc<Host>, String) {
    let check = tool_use(0, "t0", "session_read", json!({"session": "talk"}));
    let checks = vec![asks(&[check]), answer("It was right.")];
    talk_about(dir, json!("How big is it?"), checks).await
}

/// [`talk`], of `question`, where `checker` is answered with `checks`.
async fn talk_about(dir: &Path, question: Value, checks: Vec<Answer>) -> (Arc<Host>, String) {
    let read = tool_use(0, "t0", "read", json!({"path": "big"}));
    let mut replies = vec![asks(&[read]), answer("It is big.")];
    replies.extend(checks);
    let provider = serve(replies).await;
    let using = |toolset: &str| Agent {
        toolsets: Some(vec![toolset.into()]),
        ..support::agent(LEAD)
    };
    let agents = vec![("bot", using("docs_admin")), ("checker", using("reviews"))];
    let mut catalog = docs(agents, &provider.url).await;
    let reviews = Toolset {
        description: None,
        mcp: vec![],
        volumes: vec![],
        sessions: vec!["bot".into()],
        allow_destructive: false,
    };
    catalog.toolsets.insert("reviews".into(), reviews);
    let (host, url) = mounted(dir, catalog, Caller::Owner(owner())).await;
    let whose = Owner {
        id: "bot".into(),
        ..owner()
    };
    let mut updates = turn_as(&host, &whose, "talk", "bot", question).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    (host, format!("{url}/reviews/mcp"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_reads_a_session_it_is_given_the_id_of_and_its_calls_in_full() {
    let dir = tempdir().unwrap();
    let (host, url) = talk(dir.path()).await;
    let client = connect(url).await;
    let read = async |arguments: Value| {
        let read = client.call_tool(asked("session_read", arguments)).await;
        read.unwrap()
    };

    let shown = read(json!({"session": "talk"})).await;
    let shown = said(&shown);
    let line = shown.lines().find(|line| line.contains("fs.read")).unwrap();
    let number: usize = line.split_whitespace().next().unwrap().parse().unwrap();
    let whole = read(json!({"session": "talk", "calls": [number]})).await;
    let none = read(json!({"session": "talk", "calls": [0]})).await;
    let before = read(json!({"session": "talk", "before": 0})).await;

    let reading = [
        "file_list",
        "file_read",
        "Grep",
        "file_history",
        "file_diff",
        "session_read",
    ];
    assert_eq!(names(&client).await, reading);
    assert!(shown.contains("How big is it?") && shown.contains("It is big."));
    assert!(!shown.contains(&mcp::big()));
    assert!(said(&whole).contains("path: big"));
    assert!(said(&whole).contains(mcp::big().lines().next().unwrap()));
    assert_eq!(none.is_error, Some(true));
    assert_eq!((before.is_error, said(&before)), (Some(false), ""));

    let mine = client.call_tool(asked("session_read", json!({"session": SESSION_OF})));
    let missing = client.call_tool(asked("session_read", json!({"session": "nope"})));
    host.own(SESSION_OF, &owner()).await.unwrap();
    for (refused, id) in [(mine.await, SESSION_OF), (missing.await, "nope")] {
        let refused = refused.unwrap();
        assert_eq!(refused.is_error, Some(true));
        assert_eq!(
            said(&refused),
            format!("no session {id:?} can be read here")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reading_a_session_is_a_call_on_the_log_of_a_client_or_an_agent() {
    let dir = tempdir().unwrap();
    let (host, url) = talk(dir.path()).await;
    let client = connect(url).await;
    let arguments = json!({"session": "talk"});

    let read = client.call_tool(asked("session_read", arguments.clone()));
    read.await.unwrap();
    let mut updates = turn_in(&host, "check", "checker", json!("Was it right?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    for session in ["toolset:tenant:reviews:alex", "check"] {
        let head = host.head(session).await.unwrap();
        let events = host.events(session, 0, head, None).await.unwrap();
        let sent: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::CallOpened { body, .. } if body["name"] == "session_read" => Some(body),
                _ => None,
            })
            .collect();
        assert_eq!(sent.len(), 1, "{session}");
        assert_eq!(sent[0]["server"], "sessions");
        assert_eq!(sent[0]["arguments"], arguments);
        let answered = events.iter().any(|event| match event {
            Event::CallClosed { call, body, .. } if call.kind == "mcp" => {
                let body = body.as_ref().unwrap().to_string();
                body.contains("How big is it?") && body.contains("It is big.")
            }
            _ => false,
        });
        assert!(answered, "{session}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn servers_whose_tools_have_one_name_are_told_apart() {
    let dir = tempdir().unwrap();
    let mut catalog = docs(vec![], "http://unused").await;
    let more = McpServer::new(&mcp::serve().await);
    catalog.mcp.insert("fs_old".into(), more);
    let docs = catalog.toolsets.get_mut("docs").unwrap();
    (docs.mcp, docs.volumes) = (vec!["fs".into(), "fs_old".into()], vec![]);
    let (host, url) = mounted(dir.path(), catalog, Caller::Owner(owner())).await;
    let client = connect(format!("{url}/docs/mcp")).await;

    assert_eq!(names(&client).await, ["fs_ls", "fs_old_ls"]);
    let called = client
        .call_tool(asked("fs_old_ls", json!({"path": "b"})))
        .await;
    assert_eq!(called.unwrap().is_error, Some(false));

    let events = host.events(SESSION_OF, 0, Position::MAX, None).await;
    let sent = events.unwrap().into_iter().find_map(|event| match event {
        Event::CallOpened { body, .. } => Some(body),
        _ => None,
    });
    let sent = sent.unwrap();
    assert_eq!(
        (&sent["server"], &sent["name"]),
        (&json!("fs_old"), &json!("ls"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_reads_the_files_of_a_session_it_can_read_by_its_id() {
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), b"id\n1\n", "text/csv", "orders.csv").await;
    let shot = attach(dir.path(), b"\x89PNG\r\n\x1a\n", "image/png", "shot.png").await;
    let question = asking("What are these?", vec![orders, shot]);
    let (host, url) = talk_about(dir.path(), question, vec![]).await;
    let bot = Owner {
        id: "bot".into(),
        ..owner()
    };
    host.own("quiet", &bot).await.unwrap();
    host.own("mine", &owner()).await.unwrap();
    let client = connect(url).await;
    let call = async |tool: &str, arguments: Value| {
        let called = client.call_tool(asked(tool, arguments)).await;
        called.unwrap()
    };

    let shown = call("session_read", json!({"session": "talk"})).await;
    let shown = said(&shown);
    let at = refs(shown).remove(0);
    let saved = format!(
        "attachments/orders.csv (text/csv, 5 bytes, 2 lines), attachments/shot.png (image/png, \
         8 bytes), at ref {at}\n"
    );
    assert!(shown.contains(&saved), "{shown}");

    let read = async |session: &str, path: &str| {
        let read = json!({"volume": session, "ref": at, "path": path});
        call("file_read", read).await
    };
    assert_eq!(
        said(&read("talk", "attachments/orders.csv").await),
        "id\n1\n"
    );
    let shot = read("talk", "attachments/shot.png").await;
    assert!(matches!(shot.content[0], ContentBlock::Image(_)));

    for (session, why) in [
        ("quiet", "session \"quiet\" has no files"),
        ("mine", "no volume is named mine."),
        ("nope", "no volume is named nope."),
        ("", "volume"),
    ] {
        let refused = read(session, "attachments/orders.csv").await;
        assert_eq!(refused.is_error, Some(true));
        assert!(said(&refused).contains(why), "{refused:?}");
    }
    let all = volumes(dir.path());
    let bot = all.person(&person(&bot)).await.unwrap();
    let bot = substructure_volumes::Caller::Person(bot);
    let kept = all.list(&bot, Default::default());
    let kept: Vec<_> = kept.await.unwrap().into_iter().map(|it| it.name).collect();
    assert_eq!(kept, ["talk"], "asking for files makes no volume");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_names_its_own_session_or_reads_anothers_but_does_not_change_it() {
    let dir = tempdir().unwrap();
    let orders = attach(dir.path(), b"id\n1\n", "text/csv", "orders.csv").await;
    let write = |index, id, session: &str| {
        let files = json!([{"path": "a.txt", "text": "a"}]);
        let write = json!({"volume": session, "ref": "main", "files": files});
        tool_use(index, id, "file_write", write)
    };
    let list = tool_use(
        2,
        "t2",
        "file_list",
        json!({"volume": "talk", "ref": "main"}),
    );
    let asks = asks(&[write(0, "t0", "check"), write(1, "t1", "talk"), list]);
    let checks = vec![asks, answer("Done.")];
    let question = asking("What is this?", vec![orders]);
    let (host, _) = talk_about(dir.path(), question, checks).await;

    let mut updates = turn_in(&host, "check", "checker", json!("Look.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let events = host.events("check", 0, Position::MAX, None).await.unwrap();
    let closed = |name: &str, volume: &str| {
        let id = events.iter().find_map(|event| match event {
            Event::CallOpened { call, body, .. }
                if body["name"] == name && body["arguments"]["volume"] == volume =>
            {
                Some(call.id.clone())
            }
            _ => None,
        });
        let id = id.unwrap();
        let closed = events.iter().find_map(|event| match event {
            Event::CallClosed { call, outcome, .. } if call.id == id => Some(*outcome),
            _ => None,
        });
        closed.unwrap()
    };
    assert_eq!(closed("file_write", "check"), Outcome::Ok);
    assert_eq!(closed("file_list", "talk"), Outcome::Ok);
    assert_eq!(closed("file_write", "talk"), Outcome::Error);
}
