use subs_v2::Config;
use substructure_agent::{Catalog, Provider};

const EXAMPLE: &str = r#"
database = "sessions.db"
listen = "127.0.0.1:7420"
max_text_part = 32768

[llm.claude]
provider = "anthropic"
api_key_env = "CLAUDE_KEY"
max_image = 1048576

[llm.gpt]
provider = "openai"

[agent.default]
llm = "claude"
model = "claude-opus-5-5"
effort = "medium"
system_file = "prompt.md"
mcp = ["files"]

[agent.default.default]
max_inline = 4096

[mcp.files]
url = "http://localhost:8931/mcp"
headers = { authorization = "Bearer token" }
"#;

/// The example, in a directory with its prompt.
fn example() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("prompt.md"), "You help.").unwrap();
    std::fs::write(dir.path().join("subs.toml"), EXAMPLE).unwrap();
    let config = Config::read(&dir.path().join("subs.toml")).unwrap();
    (dir, config)
}

#[test]
fn the_example_parses() {
    let (_dir, config) = example();

    assert_eq!(config.database.to_str(), Some("sessions.db"));
    assert_eq!(config.listen, "127.0.0.1:7420");
    assert_eq!(config.max_text_part, 32768);
    let plain = Config::parse(&EXAMPLE.replace("max_text_part = 32768\n", "")).unwrap();
    assert_eq!(plain.max_text_part, 16 * 1024);
    let claude = &config.llm["claude"].llm;
    assert_eq!(claude.provider, Provider::Anthropic);
    assert_eq!(claude.limits(), (1024 * 1024, 20 * 1024 * 1024));
    let agent = &config.agent["default"].agent;
    assert_eq!(agent.llm, "claude");
    assert_eq!(agent.mcp, ["files"]);
    assert_eq!(agent.effort.as_deref(), Some("medium"));
    assert_eq!(
        agent.workers["default"],
        serde_json::json!({"max_inline": 4096})
    );
    let files = &config.mcp["files"];
    assert_eq!(files.url, "http://localhost:8931/mcp");
    assert_eq!(files.headers["authorization"], "Bearer token");
}

#[test]
fn a_name_that_is_not_defined_is_refused() {
    let refused = |from: &str, to: &str| {
        let text = EXAMPLE.replacen(from, to, 1);
        Config::parse(&text).err().unwrap().to_string()
    };

    assert_eq!(
        refused("llm = \"claude\"", "llm = \"opus\""),
        "agent default uses llm opus, which is not defined"
    );
    assert_eq!(
        refused("mcp = [\"files\"]", "mcp = [\"files\", \"web\"]"),
        "agent default uses mcp web, which is not defined"
    );
    assert_eq!(
        refused("effort", "system = \"You help.\"\neffort"),
        "agent default has both system and system_file"
    );
    assert_eq!(
        refused("effort", "efort"),
        "agent default has an unknown field efort"
    );
    let custom = EXAMPLE.to_owned() + "\n[agent.default.files]\nmax_lines = 100\n";
    let custom = Config::parse(&custom).unwrap();
    let workers = &custom.agent["default"].agent.workers;
    assert_eq!(workers["files"], serde_json::json!({"max_lines": 100}));
    assert!(!workers.contains_key("system_file"));
}

#[tokio::test]
async fn every_block_is_in_the_manifest_and_one_without_a_key_says_what_it_needs() {
    let (_dir, config) = example();
    let manifest = config
        .manifest(|name| (name == "CLAUDE_KEY").then(|| "key".to_owned()))
        .unwrap();

    assert_eq!(manifest.agents["default"].system, "You help.");
    let claude = manifest.llm("claude").await.unwrap().unwrap();
    assert_eq!(
        (claude.key.as_str(), claude.base_url.as_deref()),
        ("key", None)
    );
    assert!(format!("{claude:?}").contains(r#"key: "***""#));
    let missing = manifest.llm("gpt").await.err().unwrap();
    assert_eq!(missing.to_string(), "the llm gpt needs OPENAI_API_KEY set");
}
