use std::path::Path;

use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientInfo, Implementation};
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::process::Command;

/// An agent named `name`, on `workspace` of the files in `dir`, through
/// the real program.
struct Agent(RunningService<RoleClient, ClientInfo>);

impl Agent {
    async fn start(dir: &Path, name: &str, workspace: &str) -> Self {
        let mut files = Command::new(env!("CARGO_BIN_EXE_files"));
        files.args(["mcp", "--workspace", workspace, "--data"]);
        files.arg(dir.join("new/files.db"));
        let client = ClientInfo::new(
            ClientCapabilities::default(),
            Implementation::new(name, "1"),
        );
        let started = client.serve(TokioChildProcess::new(files).unwrap()).await;
        Self(started.unwrap())
    }

    /// Each text of what `tool` answers, or of why it failed.
    async fn call(&self, tool: &str, arguments: Value) -> Result<Vec<String>, String> {
        let arguments = arguments.as_object().unwrap().clone();
        let call = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
        let answer = self.0.call_tool(call).await.unwrap();
        let texts = answer.content.iter();
        let texts: Vec<String> = texts
            .map(|part| part.as_text().unwrap().text.clone())
            .collect();
        match answer.is_error {
            Some(true) => Err(texts.concat()),
            _ => Ok(texts),
        }
    }

    async fn says(&self, tool: &str, arguments: Value) -> String {
        self.call(tool, arguments).await.unwrap().join("\n")
    }

    /// The text of `path`.
    async fn text(&self, path: &str) -> String {
        let read = self.call("file_read", json!({ "path": path })).await;
        read.unwrap().remove(0)
    }
}

#[tokio::test]
async fn two_agents_share_files_and_an_old_version_comes_back_after_a_restart() {
    let dir = tempdir().unwrap();
    let claude = Agent::start(dir.path(), "claude", "main").await;
    let wrote = claude.says(
        "file_write",
        json!({"path": "notes/plan.md", "text": "one\ntwo\n"}),
    );
    assert_eq!(
        wrote.await,
        "Wrote notes/plan.md (8 bytes, 2 lines). Now at version 1."
    );

    let slack = Agent::start(dir.path(), "slack", "main").await;
    let edits = json!([
        {"old_text": "one", "new_text": "1"},
        {"old_text": "two", "new_text": "2"},
    ]);
    slack
        .says(
            "file_edit",
            json!({"path": "notes/plan.md", "edits": edits}),
        )
        .await;
    let read = claude
        .call("file_read", json!({"path": "notes/plan.md"}))
        .await;
    let about = "[notes/plan.md at version 2. That is all 2 lines.]";
    assert_eq!(read.unwrap(), ["1\n2\n", about]);

    let grep = json!({"pattern": "2", "glob": "*.md", "-B": 1});
    let found = claude.says("Grep", grep).await;
    assert_eq!(found, "notes/plan.md-1-1\nnotes/plan.md:2:2");
    let grep = json!({"pattern": "\\d", "head_limit": 1, "output_mode": "content"});
    let more = "notes/plan.md:1:1\n[There is more. Narrow the search, or go on with offset 1.]";
    assert_eq!(claude.says("Grep", grep).await, more);

    drop((claude, slack));
    let later = Agent::start(dir.path(), "later", "main").await;
    let history = later.says("file_history", json!({})).await;
    let by: Vec<&str> = history
        .lines()
        .map(|line| line.split(", ").nth(2).unwrap())
        .collect();
    assert_eq!(
        by,
        [
            "by slack: edit notes/plan.md",
            "by claude: write notes/plan.md"
        ]
    );
    let restore = json!({"from": "notes/plan.md", "from_version": 1});
    later.says("file_copy", restore).await;
    assert_eq!(later.text("notes/plan.md").await, "one\ntwo\n");
}

#[tokio::test]
async fn a_file_is_replaced_only_by_who_read_it_and_edits_are_all_or_none() {
    let dir = tempdir().unwrap();
    let agent = Agent::start(dir.path(), "claude", "main").await;
    let write = async |text: &str, version: Option<u64>| {
        let write = json!({"path": "a.txt", "text": text, "if_version": version});
        agent.call("file_write", write).await
    };
    write("one", None).await.unwrap();
    assert!(write("two", None).await.unwrap_err().contains("Read it"));
    write("two", Some(1)).await.unwrap();
    assert!(
        write("three", Some(1))
            .await
            .unwrap_err()
            .contains("changed")
    );

    let edits = json!([
        {"old_text": "two", "new_text": "2"},
        {"old_text": "missing", "new_text": "x"},
    ]);
    let edit = agent
        .call("file_edit", json!({"path": "a.txt", "edits": edits}))
        .await;
    assert_eq!(edit.unwrap_err(), "the text to replace is not in the file");
    assert_eq!(agent.text("a.txt").await, "two");

    agent.says("file_delete", json!({"path": "a.txt"})).await;
    assert_eq!(agent.says("file_list", json!({})).await, "No files.");
    let old = json!({"path": "a.txt", "version": 2});
    assert!(
        agent
            .says("file_read", old)
            .await
            .starts_with("two\n[a.txt at version 2.")
    );
}

#[tokio::test]
async fn agents_that_start_at_once_open_one_workspace_and_another_name_is_another() {
    let dir = tempdir().unwrap();
    let start = |name| Agent::start(dir.path(), name, "main");
    let (one, two, three) = tokio::join!(start("one"), start("two"), start("three"));
    let write = |path| json!({"path": path, "text": "x"});
    tokio::join!(
        one.says("file_write", write("1")),
        two.says("file_write", write("2")),
        three.says("file_write", write("3")),
    );
    let all = "1 (1 bytes, 1 line)\n2 (1 bytes, 1 line)\n3 (1 bytes, 1 line)";
    for agent in [&one, &two, &three] {
        assert_eq!(agent.says("file_list", json!({})).await, all);
    }
    let other = Agent::start(dir.path(), "one", "other").await;
    assert_eq!(other.says("file_list", json!({})).await, "No files.");
}

/// `files` with `arguments`, on the files in `dir`.
fn files(dir: &Path, arguments: &[&str]) -> Command {
    let mut files = Command::new(env!("CARGO_BIN_EXE_files"));
    files.args(arguments).arg("--data");
    files.arg(dir.join("new/files.db")).kill_on_drop(true);
    files
}

async fn ran(dir: &Path, arguments: &[&str]) -> String {
    let ran = files(dir, arguments).output().await.unwrap();
    assert!(ran.status.success(), "{ran:?}");
    String::from_utf8(ran.stdout).unwrap()
}

#[tokio::test]
async fn an_agent_publishes_a_site_updates_it_and_a_person_shares_it() {
    let dir = tempdir().unwrap();
    let dir = dir.path();
    let agent = Agent::start(dir, "claude", "main").await;
    let write = async |path: &str, text: &str, version: Option<u64>| {
        let write = json!({"path": path, "text": text, "if_version": version});
        agent.says("file_write", write).await
    };
    write("site/index.html", "<h1>one</h1>", None).await;
    write("site/docs/a b.md", "é", None).await;
    let publish = json!({"path": "site", "title": "My site"});
    let said = agent.says("file_publish", publish).await;
    assert!(said.starts_with("Published \"My site\", version 1, at http://"));
    let url = said
        .split_whitespace()
        .find(|word| word.starts_with("http://"));
    let host = url
        .unwrap()
        .strip_prefix("http://")
        .unwrap()
        .split(':')
        .next()
        .unwrap();

    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let mut serving = files(dir, &["pages", "--port", &port.to_string()]);
    let _serving = serving.spawn().unwrap();
    let get = async |host: &str, path: &str| {
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        let client = client.build().unwrap();
        for _ in 0..100 {
            let get = client.get(format!("http://127.0.0.1:{port}{path}"));
            if let Ok(answer) = get.header("host", host).send().await {
                return answer;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("pages are not served");
    };
    let page = get(host, "/").await;
    assert_eq!(page.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(page.text().await.unwrap(), "<h1>one</h1>");
    assert_eq!(get(host, "/docs").await.headers()["location"], "/docs/");
    let list = get(host, "/docs/").await.text().await.unwrap();
    assert!(
        list.contains("<a href=\"./a%20b%2Emd\">a b.md</a>"),
        "{list}"
    );
    assert_eq!(get(host, "/docs/a%20b.md").await.text().await.unwrap(), "é");
    for (host, path) in [
        (host, "/nope"),
        (host, "/../files.db"),
        (host, "/%2e%2e/files.db"),
        ("other.localhost", "/"),
        ("127.0.0.1", "/"),
        (host.split('.').next().unwrap(), "/"),
    ] {
        assert_eq!(get(host, path).await.status(), 404, "{host}{path}");
    }

    write("site/index.html", "<h1>two</h1>", Some(1)).await;
    assert_eq!(get(host, "/").await.text().await.unwrap(), "<h1>one</h1>");
    let again = agent.says("file_publish", json!({"path": "site"})).await;
    assert!(again.starts_with("Published \"My site\", version 2, at") && again.contains(host));
    assert_eq!(get(host, "/").await.text().await.unwrap(), "<h1>two</h1>");

    let shared = ran(dir, &["share", url.unwrap()]).await;
    assert_eq!(shared, "My site: anyone with the link\n");
    assert!(
        ran(dir, &["list"])
            .await
            .contains("My site (anyone with the link)")
    );
    let blind = agent.call("file_publish", json!({"path": "site"})).await;
    assert!(blind.unwrap_err().contains("anyone with the link"));
    let known = json!({"path": "site", "audience": "link"});
    agent.call("file_publish", known).await.unwrap();
    assert_eq!(ran(dir, &["unshare", host]).await, "My site: private\n");
}
