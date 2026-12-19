use std::time::Duration;

use serde_json::json;
use subs_v2::Config;
use substructure_agent::{Catalog, Input, Price, Profile, Provider, Subagent};

const EXAMPLE: &str = r#"
database = "sessions.db"
listen = "127.0.0.1:7420"
max_text_part = "32KB"
max_blob = "64MB"

[llm.claude]
provider = "anthropic"
api_key_env = "CLAUDE_KEY"
retries = 5
max_retry_wait = "2m"
stream_timeout = "90s"

[llm.gpt]
provider = "openai"

[agent.default]
llm = "claude"
model = "claude-opus-5-5"
effort = "medium"
max_tokens = 16000
cache_ttl = "1h"
system_file = "prompt.md"
mcp = ["files"]
max_inline = 4096
max_depth = 3
subagents = [
  {name = "researcher", description = "Finds sources.", agent = "researcher", config = {effort = "low"}},
  {name = "part", description = "Works on a part.", agent = "default"},
]

[agent.researcher]
llm = "claude"
model = "claude-opus-5-5"
worker = "files"

[worker.files]
url = "https://my-app.example/worker"
headers = { authorization = "Bearer worker" }
timeout = "20s"

[executor.read_file]
url = "https://my-app.example/read-file"
headers = { authorization = "Bearer executor" }

[mcp.files]
url = "http://localhost:8931/mcp"
headers = { authorization = "Bearer token" }
timeout = "30s"

[llm.claude.model."claude-opus-5-5"]
context = 200000
inputs = ["text", "pdf"]
max_image = "1MB"
cache = ["5m"]
price = { input = 4, output = 20, cache_read = 0.4, cache_write = 5 }

[llm.local]
provider = "openai"
base_url = "http://gpu-box:8000/v1"

[llm.local.model."qwen3-coder"]
context = 128000
inputs = ["text"]
price = { input = 0, output = 0 }
"#;

/// The least a config says.
const MINIMAL: &str = "database = \"s.db\"\nlisten = \"127.0.0.1:0\"\n\
     [llm.gpt]\nprovider = \"openai\"\n\
     [agent.default]\nllm = \"gpt\"\nmodel = \"gpt-5.1\"\n";

/// Why the example, with its first `from` made `to`, is refused.
fn refused(from: &str, to: &str) -> String {
    let text = EXAMPLE.replacen(from, to, 1);
    Config::parse(&text).err().unwrap().to_string()
}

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
    assert_eq!(
        (config.max_text_part, config.max_blob),
        (32 << 10, 64 << 20)
    );
    let claude = &config.llm["claude"];
    assert_eq!(claude.provider, Provider::Anthropic);
    assert_eq!(claude.retries, 5);
    assert_eq!(claude.max_retry_wait, Duration::from_secs(120));
    assert_eq!(claude.stream_timeout, Duration::from_secs(90));
    let agent = &config.agent["default"].agent;
    assert_eq!(agent.llm.as_deref(), Some("claude"));
    assert_eq!(agent.mcp.as_deref(), Some(&["files".to_owned()][..]));
    assert_eq!(agent.effort.as_deref(), Some("medium"));
    assert_eq!(agent.max_tokens, Some(16000));
    assert_eq!(agent.cache_ttl.as_deref(), Some("1h"));
    assert_eq!((agent.max_inline, agent.max_depth), (Some(4096), Some(3)));
    assert_eq!(agent.worker, None);
    let subagents = agent.subagents.as_deref().unwrap();
    let researcher = Subagent {
        name: "researcher".into(),
        description: "Finds sources.".into(),
        agent: Some("researcher".into()),
        config: Some(json!({"effort": "low"})),
    };
    assert_eq!(subagents[0], researcher);
    assert_eq!(subagents[1].agent.as_deref(), Some("default"));
    let researcher = &config.agent["researcher"].agent;
    assert_eq!(researcher.worker.as_deref(), Some("files"));
    let worker = &config.worker["files"];
    assert_eq!(worker.url, "https://my-app.example/worker");
    assert_eq!(worker.headers.0["authorization"], "Bearer worker");
    assert_eq!(worker.timeout, Duration::from_secs(20));
    let read_file = &config.executor["read_file"];
    assert_eq!(read_file.url, "https://my-app.example/read-file");
    assert_eq!(read_file.headers.0["authorization"], "Bearer executor");
    assert_eq!(read_file.timeout, Duration::from_secs(600));
    let shown = format!("{worker:?} {read_file:?}");
    assert!(!shown.contains("Bearer"), "{shown}");
    let files = &config.mcp["files"];
    assert_eq!(files.url, "http://localhost:8931/mcp");
    assert_eq!(files.headers.0["authorization"], "Bearer token");
    assert_eq!(files.timeout, Duration::from_secs(30));
    let opus = &claude.models["claude-opus-5-5"];
    assert_eq!(
        *opus,
        Profile {
            context: Some(200_000),
            inputs: Some(vec![Input::Text, Input::Pdf]),
            max_image: Some(1 << 20),
            cache: Some(vec!["5m".into()]),
            price: Some(Price {
                input: Some(4.0),
                output: Some(20.0),
                cache_read: Some(0.4),
                cache_write: Some(5.0),
            }),
            ..Profile::default()
        }
    );
    let local = &config.llm["local"];
    let free = Price {
        input: Some(0.0),
        output: Some(0.0),
        ..Price::default()
    };
    assert_eq!(local.models["qwen3-coder"].price, Some(free));
    assert_eq!(local.profile("qwen3-coder"), local.models["qwen3-coder"]);
    let bytes = Config::parse(&EXAMPLE.replacen("\"1MB\"", "1048576", 1)).unwrap();
    assert_eq!(bytes.llm["claude"].models["claude-opus-5-5"], *opus);
}

#[test]
fn unwritten_settings_are_the_usual_ones() {
    let plain = Config::parse(&format!(
        "{MINIMAL}[mcp.files]\nurl = \"http://localhost:8931/mcp\"\n\
         [worker.files]\nurl = \"http://localhost:8932/worker\"\n"
    ))
    .unwrap();

    assert_eq!((plain.max_text_part, plain.max_blob), (16 << 10, 32 << 20));
    let gpt = &plain.llm["gpt"];
    let usual = (3, Duration::from_secs(60), Duration::from_secs(300));
    assert_eq!((gpt.retries, gpt.max_retry_wait, gpt.stream_timeout), usual);
    assert_eq!(plain.mcp["files"].timeout, Duration::from_secs(10));
    let agent = &plain.agent["default"].agent;
    assert_eq!((&agent.worker, &agent.subagents), (&None, &None));
    let files = &plain.worker["files"];
    assert_eq!(files.timeout, Duration::from_secs(60));
}

#[test]
fn a_size_or_duration_must_say_its_unit() {
    let size = refused("\"64MB\"", "\"64 MB\"");
    assert!(
        size.contains(r#""64 MB" is not a size, such as "32MB""#),
        "{size}"
    );
    let duration = refused("\"90s\"", "\"90\"");
    assert!(
        duration.contains(r#""90" is not a duration, such as "30s""#),
        "{duration}"
    );
    let field = refused("cache = ", "caches = ");
    assert!(field.contains("unknown field `caches`"), "{field}");
    let field = refused("retries", "retry");
    assert!(field.contains("unknown field `retry`"), "{field}");
    let base = refused("timeout = \"20s\"", "base = \"default\"");
    assert!(base.contains("unknown field `base`"), "{base}");
    let mode = refused(
        "agent = \"default\"}",
        "agent = \"default\", mode = \"any\"}",
    );
    assert!(mode.contains("unknown field `mode`"), "{mode}");
    let preset = refused("effort", "efort");
    assert!(preset.contains("unknown field `efort`"), "{preset}");
    let table = EXAMPLE.to_owned() + "\n[agent.default.default]\nmax_lines = 100\n";
    let table = Config::parse(&table).err().unwrap().to_string();
    assert!(table.contains("unknown field `default`"), "{table}");
}

#[test]
fn a_name_that_is_not_defined_is_refused() {
    assert_eq!(
        refused("llm = \"claude\"", "llm = \"opus\""),
        "agent default uses llm opus, which is not defined"
    );
    assert_eq!(
        refused("mcp = [\"files\"]", "mcp = [\"files\", \"web\"]"),
        "agent default uses mcp web, which is not defined"
    );
    assert_eq!(
        refused("worker = \"files\"", "worker = \"web\""),
        "agent researcher uses worker web, which is not defined"
    );
    assert_eq!(
        refused("agent = \"researcher\"", "agent = \"critic\""),
        "agent default uses agent critic, which is not defined"
    );
    assert_eq!(
        refused("{effort = \"low\"}", "{efort = \"low\"}"),
        "agent default's subagent researcher has a config with no field efort"
    );
    assert_eq!(
        refused("name = \"part\"", "name = \"researcher\""),
        "agent default has two subagents named researcher"
    );
    assert_eq!(
        refused(", agent = \"default\"}", "}"),
        "agent default's subagent part names no agent and no config"
    );
    assert_eq!(
        refused("effort = \"medium\"", "system = \"You help.\""),
        "agent default has both system and system_file"
    );
}

#[test]
fn a_presets_compaction_is_a_config_patch_on_a_defined_llm() {
    let compaction = |table: &str| {
        let text = format!("{MINIMAL}compaction = {table}\n");
        Config::parse(&text).map(|config| config.agent["default"].agent.compaction.clone())
    };
    let small = compaction("{ llm = \"gpt\", model = \"gpt-5.1-mini\", effort = \"low\" }");
    let small = serde_json::to_value(small.unwrap()).unwrap();
    let wanted = serde_json::json!({"llm": "gpt", "model": "gpt-5.1-mini", "effort": "low"});
    assert_eq!(small, wanted);
    assert_eq!(
        compaction("{ efort = \"low\" }").unwrap_err().to_string(),
        "agent default's compaction has no field efort"
    );
    assert_eq!(
        compaction("{ llm = \"opus\", model = \"x\" }")
            .unwrap_err()
            .to_string(),
        "agent default's compaction uses llm opus, which is not defined"
    );
}

#[tokio::test]
async fn every_block_is_in_the_manifest_and_one_without_a_key_says_what_it_needs() {
    let (_dir, config) = example();
    let manifest = config
        .manifest(|name| (name == "CLAUDE_KEY").then(|| "key".to_owned()))
        .unwrap();

    assert_eq!(
        manifest.agents["default"].system.as_deref(),
        Some("You help.")
    );
    let files = manifest.worker("local", "files").await.unwrap().unwrap();
    assert_eq!(files.url, "https://my-app.example/worker");
    let read_file = manifest
        .executor("local", "read_file")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read_file.url, "https://my-app.example/read-file");
    assert_eq!(manifest.executor("local", "model").await.unwrap(), None);
    let claude = manifest.llm("local", "claude").await.unwrap().unwrap();
    assert_eq!(
        (claude.key.0.as_str(), claude.base_url.as_deref()),
        ("key", None)
    );
    assert!(format!("{claude:?}").contains(r#"key: "***""#));
    let opus = manifest
        .model("local", "claude", "claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(opus.context, Some(200_000));
    assert_eq!(opus.max_output, Some(128_000));
    let missing = manifest.llm("local", "gpt").await.err().unwrap();
    assert_eq!(missing.to_string(), "the llm gpt needs OPENAI_API_KEY set");
}

#[test]
fn a_remote_executor_of_a_built_in_kind_or_a_remote_worker_named_default_is_refused() {
    let remote = |table: &str| {
        let text = format!("{MINIMAL}[{table}]\nurl = \"http://localhost:1\"\n");
        Config::parse(&text).err().unwrap().to_string()
    };

    for kind in ["model", "mcp", "files", "decide", "timer", "branch"] {
        let built_in = format!("executor {kind} is built in, so it can't be remote");
        assert_eq!(remote(&format!("executor.{kind}")), built_in);
    }
    let built_in = "worker default is built in, so it can't be remote";
    assert_eq!(remote("worker.default"), built_in);
}
