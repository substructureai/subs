use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientInfo, Implementation};
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::process::Command;

/// An agent named `name`, on `volume` of the files in `dir`, through
/// the real program.
struct Agent(RunningService<RoleClient, ClientInfo>);

impl Agent {
    async fn start(dir: &Path, name: &str, volume: &str) -> Self {
        let mut files = Command::new(env!("CARGO_BIN_EXE_files"));
        files.args(["mcp", "--volume", volume, "--data"]);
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

    /// The ref `tool` answers with.
    async fn makes(&self, tool: &str, arguments: Value) -> String {
        let made: Value = serde_json::from_str(&self.says(tool, arguments).await).unwrap();
        made["ref"].as_str().unwrap().to_owned()
    }

    /// The text of `path` at `at`.
    async fn text(&self, at: &str, path: &str) -> String {
        let read = json!({ "ref": at, "path": path });
        self.says("file_read", read).await
    }

    /// The ref of `text` written at `path`, put in `main`.
    async fn write(&self, path: &str, text: &str) -> String {
        let files = json!([{ "path": path, "text": text }]);
        let write = json!({ "ref": "main", "files": files });
        let made = self.makes("file_write", write).await;
        let merge = json!({ "from": made, "into": "main" });
        self.makes("file_merge", merge).await
    }
}

#[tokio::test]
async fn two_agents_share_files_and_an_old_snapshot_comes_back_after_a_restart() {
    let dir = tempdir().unwrap();
    let claude = Agent::start(dir.path(), "claude", "files").await;
    let files = json!([{ "path": "notes/plan.md", "text": "one\ntwo\n" }]);
    let wrote = json!({ "ref": "main", "files": files });
    let wrote: Value = serde_json::from_str(&claude.says("file_write", wrote).await).unwrap();
    assert_eq!(
        wrote["changed"],
        json!(["notes/plan.md (8 bytes, 2 lines)"])
    );
    let first = wrote["ref"].as_str().unwrap();
    assert_eq!(claude.text(first, "notes/plan.md").await, "one\ntwo\n");
    let main = json!({ "ref": "main", "path": "notes/plan.md" });
    assert!(
        claude.call("file_read", main).await.is_err(),
        "main is as it was"
    );
    let merged = claude
        .says("file_merge", json!({ "from": first, "into": "main" }))
        .await;
    let merged: Value = serde_json::from_str(&merged).unwrap();
    assert_eq!(merged, json!({ "ref": first, "moved": "main" }));

    let slack = Agent::start(dir.path(), "slack", "files").await;
    let edits = json!([
        { "path": "notes/plan.md", "old_text": "one", "new_text": "1" },
        { "path": "notes/plan.md", "old_text": "two", "new_text": "2" },
    ]);
    let edited = slack
        .makes("file_edit", json!({ "ref": "main", "edits": edits }))
        .await;
    assert_eq!(claude.text(&edited, "notes/plan.md").await, "1\n2\n");
    let diff = claude
        .says("file_diff", json!({ "from": "main", "to": edited }))
        .await;
    let wanted = "--- a/notes/plan.md\n+++ b/notes/plan.md\n@@ -1,2 +1,2 @@\n-one\n-two\n+1\n+2\n";
    assert_eq!(diff, wanted);

    let grep = json!({ "ref": edited, "pattern": "2", "glob": "*.md", "-B": 1 });
    let found = claude.says("Grep", grep).await;
    assert_eq!(found, "notes/plan.md-1-1\nnotes/plan.md:2:2");
    let grep =
        json!({ "ref": edited, "pattern": "\\d", "head_limit": 1, "output_mode": "content" });
    let more = "notes/plan.md:1:1\n[There is more. Narrow the search, or go on with offset 1.]";
    assert_eq!(claude.says("Grep", grep).await, more);

    drop((claude, slack));
    let later = Agent::start(dir.path(), "later", "files").await;
    let history = later.says("file_history", json!({ "ref": edited })).await;
    let by: Vec<&str> = history
        .lines()
        .map(|line| line.split(", ").nth(2).unwrap())
        .collect();
    let wanted = [
        "by slack: edit notes/plan.md",
        "by claude: write notes/plan.md",
    ];
    assert_eq!(by, wanted);
    let restore = json!({ "ref": edited, "from": "notes/plan.md", "from_ref": first });
    let restored = later.makes("file_copy", restore).await;
    assert_eq!(later.text(&restored, "notes/plan.md").await, "one\ntwo\n");
}

#[tokio::test]
async fn what_fails_says_why_and_changes_nothing() {
    let dir = tempdir().unwrap();
    let agent = Agent::start(dir.path(), "claude", "files").await;
    let at = agent.write("a.txt", "two two").await;
    let fails = async |tool: &str, arguments: Value| agent.call(tool, arguments).await.unwrap_err();
    let edit = |old: &str| {
        let edits = json!([
            { "path": "a.txt", "old_text": "two two", "new_text": "2 2 two" },
            { "path": "a.txt", "old_text": old, "new_text": "x" },
        ]);
        json!({ "ref": at, "edits": edits })
    };
    let missing = fails("file_edit", edit("missing")).await;
    assert!(
        missing.starts_with("old_text is not in a.txt."),
        "{missing}"
    );
    let twice = fails("file_edit", edit("2")).await;
    assert!(
        twice.starts_with("old_text is in a.txt 2 times."),
        "{twice}"
    );
    let unknown = fails("file_list", json!({ "ref": "4f0b8d31" })).await;
    let wanted = "your files has no snapshot or branch \"4f0b8d31\". Its branches: main.";
    assert_eq!(unknown, wanted);
    let unknown = fails("file_list", json!({ "ref": "main", "volume": "beans" })).await;
    assert_eq!(unknown, "no volume is named beans. There are: files");
    let old = json!({ "ref": at, "path": "a.txt", "start_line": 2 });
    let old = fails("file_read", old).await;
    assert!(old.contains("unknown field `start_line`"), "{old}");
    let wrong = fails("file_list", json!({})).await;
    assert_eq!(
        wrong,
        "file_list's arguments are wrong: missing field `ref`"
    );

    let delete = json!({ "ref": at, "paths": ["a.txt"] });
    let deleted = agent.makes("file_delete", delete).await;
    let list = json!({ "ref": deleted });
    assert_eq!(agent.says("file_list", list).await, "No files.");
    assert_eq!(agent.text(&at, "a.txt").await, "two two");
}

#[tokio::test]
async fn a_long_file_is_read_in_parts() {
    let dir = tempdir().unwrap();
    let agent = Agent::start(dir.path(), "claude", "files").await;
    let lines: String = (1..=2500).map(|n| format!("{n}\n")).collect();
    let at = agent.write("a", &lines).await;
    let read = agent.text(&at, "a").await;
    assert!(read.ends_with("\n2000\n[Lines 1-2000 of 2500. Read on from offset 2001.]"));
    let rest = json!({ "ref": at, "path": "a", "offset": 2499 });
    assert_eq!(agent.says("file_read", rest).await, "2499\n2500\n");
    let some = json!({ "ref": at, "path": "a", "offset": 2, "limit": 2 });
    assert_eq!(agent.says("file_read", some).await, "2\n3\n");
}

#[tokio::test]
async fn a_long_line_is_cut_and_says_so() {
    let dir = tempdir().unwrap();
    let agent = Agent::start(dir.path(), "claude", "files").await;
    let long = "x".repeat(60_000);
    let at = agent.write("one", &long).await;
    let read = agent.text(&at, "one").await;
    let cut = "x\n[Line 1 is cut: these are the first 50000 of its 60000 bytes.]";
    assert!(read.ends_with(cut), "{}", &read[49_990..]);
    let at = agent.write("two", &format!("{long}\nend\n")).await;
    let read = agent.text(&at, "two").await;
    let cut =
        "[Line 1 is cut: these are the first 50000 of its 60001 bytes. Read on from offset 2.]";
    assert!(read.ends_with(cut), "{}", &read[49_990..]);
}

/// A PDF of `count` pages, each wider than the one before, from 61.
fn pdf(count: usize) -> String {
    let kids: String = (0..count).map(|n| format!("{} 0 R ", n + 3)).collect();
    let mut objects = vec![
        "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
        format!("<</Type/Pages/Count {count}/Kids[{kids}]>>"),
    ];
    let page = |n| format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 {} 80]>>", 60 + n);
    objects.extend((1..=count).map(page));
    let mut pdf = "%PDF-1.7\n".to_owned();
    let mut table = String::new();
    for (n, object) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", pdf.len());
        pdf += &format!("{} 0 obj\n{object}\nendobj\n", n + 1);
    }
    let (size, at) = (objects.len() + 1, pdf.len());
    pdf + &format!(
        "xref\n0 {size}\n0000000000 65535 f \n{table}trailer\n<</Size {size}/Root 1 0 R>>\n\
         startxref\n{at}\n%%EOF"
    )
}

#[tokio::test]
async fn a_pdf_is_read_whole_or_some_of_its_pages() {
    let dir = tempdir().unwrap();
    let agent = Agent::start(dir.path(), "claude", "files").await;
    let whole = pdf(12);
    let at = agent.write("docs/a.pdf", &whole).await;
    let read = async |mut part: Value| {
        (part["ref"], part["path"]) = (json!(at), json!("docs/a.pdf"));
        let read = CallToolRequestParams::new("file_read")
            .with_arguments(part.as_object().unwrap().clone());
        let read = agent.0.call_tool(read).await.unwrap();
        let read = serde_json::to_value(&read.content[0]).unwrap()["resource"].take();
        assert_eq!(read["mimeType"], "application/pdf");
        assert_eq!(read["uri"], "a.pdf");
        STANDARD.decode(read["blob"].as_str().unwrap()).unwrap()
    };
    // The width of each page kept, in order.
    let widths = |pdf: &[u8]| {
        let pdf = String::from_utf8(pdf.to_vec()).unwrap();
        let boxes = pdf.split("/MediaBox [0 0 ").skip(1);
        let widths = boxes.map(|rest| rest.split(' ').next().unwrap().parse().unwrap());
        widths.collect::<Vec<u32>>()
    };
    assert_eq!(read(json!({})).await, whole.as_bytes());
    let some = read(json!({ "offset": 2, "limit": 2 })).await;
    assert_eq!(widths(&some), [62, 63]);
    let rest = read(json!({ "offset": 11 })).await;
    assert_eq!(widths(&rest), [71, 72]);
    let first = read(json!({ "limit": 1 })).await;
    assert_eq!(widths(&first), [61]);

    let past = json!({ "ref": at, "path": "docs/a.pdf", "offset": 13 });
    let past = agent.call("file_read", past).await.unwrap_err();
    assert_eq!(past, "Cannot read docs/a.pdf: it has 12 pages.");
    let at = agent.write("bad.pdf", "%PDF-1.7 nonsense").await;
    let bad = json!({ "ref": at, "path": "bad.pdf", "offset": 1 });
    let bad = agent.call("file_read", bad).await.unwrap_err();
    assert_eq!(bad, "Cannot read bad.pdf: it is not a valid PDF.");
}

#[tokio::test]
async fn the_tools_say_what_they_take() {
    let dir = tempdir().unwrap();
    let agent = Agent::start(dir.path(), "claude", "files").await;
    let tools = agent.0.list_all_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| &*tool.name).collect();
    let wanted = [
        "file_list",
        "file_read",
        "Grep",
        "file_history",
        "file_diff",
        "file_write",
        "file_edit",
        "file_copy",
        "file_delete",
        "file_merge",
        "file_publish",
    ];
    assert_eq!(names, wanted);
    for tool in &tools {
        let schema = Value::Object((*tool.input_schema).clone());
        let text = schema.to_string();
        assert!(!text.contains("$ref") && !text.contains("null"), "{text}");
        let hints = tool.annotations.as_ref().unwrap();
        assert!(hints.read_only_hint == Some(true) || hints.destructive_hint == Some(false));
    }
    let edit = &tools[6].input_schema;
    assert_eq!(edit["required"], json!(["ref", "edits"]));
    let replace = &edit["properties"]["edits"]["items"];
    assert_eq!(replace["required"], json!(["path", "old_text", "new_text"]));
}

#[tokio::test]
async fn agents_that_start_at_once_open_one_volume_and_another_name_is_another() {
    let dir = tempdir().unwrap();
    let start = |name| Agent::start(dir.path(), name, "files");
    let (one, two, three) = tokio::join!(start("one"), start("two"), start("three"));
    tokio::join!(
        one.write("1", "x"),
        two.write("2", "x"),
        three.write("3", "x")
    );
    let all = "1 (1 bytes, 1 line)\n2 (1 bytes, 1 line)\n3 (1 bytes, 1 line)";
    let main = json!({ "ref": "main" });
    for agent in [&one, &two, &three] {
        assert_eq!(agent.says("file_list", main.clone()).await, all);
    }
    let other = Agent::start(dir.path(), "one", "other").await;
    assert_eq!(other.says("file_list", main).await, "No files.");
    let copy = json!({ "ref": "main", "from_volume": "files", "from": "2", "to": "d/two" });
    let copied = other.makes("file_copy", copy).await;
    assert_eq!(other.text(&copied, "d/two").await, "x");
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
    let agent = Agent::start(dir, "claude", "files").await;
    agent.write("site/index.html", "<h1>one</h1>").await;
    agent.write("site/docs/a b.md", "é").await;
    let publish = json!({"ref": "main", "path": "site", "title": "My site"});
    let said = agent.says("file_publish", publish).await;
    assert!(said.starts_with("Published \"My site\" at http://"));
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

    agent.write("site/index.html", "<h1>two</h1>").await;
    assert_eq!(get(host, "/").await.text().await.unwrap(), "<h1>one</h1>");
    let again = agent
        .says("file_publish", json!({"ref": "main", "path": "site"}))
        .await;
    assert!(again.starts_with("Published \"My site\" at") && again.contains(host));
    assert_eq!(get(host, "/").await.text().await.unwrap(), "<h1>two</h1>");

    let shared = ran(dir, &["share", url.unwrap()]).await;
    assert_eq!(shared, "My site: anyone with the link\n");
    assert!(
        ran(dir, &["list"])
            .await
            .contains("My site (anyone with the link)")
    );
    let blind = agent
        .call("file_publish", json!({"ref": "main", "path": "site"}))
        .await;
    assert!(blind.unwrap_err().contains("anyone with the link"));
    let known = json!({"ref": "main", "path": "site", "audience": "link"});
    agent.call("file_publish", known).await.unwrap();
    assert_eq!(ran(dir, &["unshare", host]).await, "My site: private\n");
}
