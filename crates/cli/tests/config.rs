use std::time::Duration;

use subs_v2::Config;
use substructure_agent::{Base, Catalog, Context, Input, Mode, Price, Profile, Provider, Subagent};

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
subagents = [{agent = "researcher", mode = "any"}, {agent = "default", description = "Works on a part.", context = "fork"}]

[agent.default.default]
max_inline = 4096
max_depth = 3
subagent_tools = "single"

[agent.researcher]
description = "Finds and summarises sources."
llm = "claude"
model = "claude-opus-5-5"
worker = "files"

[worker.files]
url = "https://my-app.example/worker"
base = "default"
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
    assert_eq!(agent.llm, "claude");
    assert_eq!(agent.mcp, ["files"]);
    assert_eq!(agent.effort.as_deref(), Some("medium"));
    assert_eq!(agent.max_tokens, Some(16000));
    assert_eq!(agent.cache_ttl.as_deref(), Some("1h"));
    assert_eq!(
        agent.workers["default"],
        serde_json::json!({"max_inline": 4096, "max_depth": 3, "subagent_tools": "single"})
    );
    assert_eq!(agent.worker, "default");
    let fork = Subagent {
        agent: "default".into(),
        description: Some("Works on a part.".into()),
        context: Context::Fork,
        mode: Mode::Blocking,
    };
    assert_eq!(agent.subagents[1], fork);
    assert_eq!(agent.subagents[0].mode, Mode::Any);
    let researcher = &config.agent["researcher"].agent;
    assert_eq!(researcher.worker, "files");
    assert_eq!(
        researcher.description.as_deref(),
        Some("Finds and summarises sources.")
    );
    let worker = &config.worker["files"];
    assert_eq!(worker.url, "https://my-app.example/worker");
    assert_eq!(worker.base, Some(Base::Default));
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
    let plain = Config::parse(
        "database = \"s.db\"\nlisten = \"127.0.0.1:0\"\n\
         [llm.gpt]\nprovider = \"openai\"\n\
         [agent.default]\nllm = \"gpt\"\nmodel = \"gpt-5.1\"\n\
         [mcp.files]\nurl = \"http://localhost:8931/mcp\"\n\
         [worker.files]\nurl = \"http://localhost:8932/worker\"\n",
    )
    .unwrap();

    assert_eq!((plain.max_text_part, plain.max_blob), (16 << 10, 32 << 20));
    let gpt = &plain.llm["gpt"];
    let usual = (3, Duration::from_secs(60), Duration::from_secs(300));
    assert_eq!((gpt.retries, gpt.max_retry_wait, gpt.stream_timeout), usual);
    assert_eq!(plain.mcp["files"].timeout, Duration::from_secs(10));
    let agent = &plain.agent["default"].agent;
    assert_eq!(
        (agent.worker.as_str(), agent.description.as_ref()),
        ("default", None)
    );
    assert!(agent.subagents.is_empty());
    let files = &plain.worker["files"];
    assert_eq!((files.base, files.timeout), (None, Duration::from_secs(60)));
}

#[test]
fn a_size_or_duration_must_say_its_unit() {
    let refused = |from: &str, to: &str| {
        let text = EXAMPLE.replacen(from, to, 1);
        Config::parse(&text).err().unwrap().to_string()
    };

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
    let base = refused("base = \"default\"", "base = \"plain\"");
    assert!(base.contains("unknown variant `plain`"), "{base}");
    let mode = refused("\"any\"", "\"either\"");
    assert!(mode.contains("unknown variant `either`"), "{mode}");
    let context = refused("\"fork\"", "\"copy\"");
    assert!(context.contains("unknown variant `copy`"), "{context}");
}

#[test]
fn a_top_level_model_table_says_where_it_moved() {
    let text = "database = \"s.db\"\nlisten = \"127.0.0.1:0\"\n\
                [llm.claude]\nprovider = \"anthropic\"\n\
                [agent.default]\nllm = \"claude\"\nmodel = \"claude-opus-5-5\"\n\
                [model.\"claude-opus-5-5\"]\ncontext = 1000\n";

    let error = Config::parse(text).err().unwrap().to_string();

    assert_eq!(error, r#"[model."id"] is now [llm.NAME.model."id"]"#);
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
        refused("worker = \"files\"", "worker = \"web\""),
        "agent researcher uses worker web, which is not defined"
    );
    assert_eq!(
        refused("{agent = \"researcher\"", "{agent = \"critic\""),
        "agent default uses subagent critic, which is not defined"
    );
    assert_eq!(
        refused(
            "{agent = \"default\", description",
            "{agent = \"researcher\", description"
        ),
        "agent default forks researcher: a fork keeps default's config"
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
    let files = manifest.worker("files").await.unwrap().unwrap();
    assert_eq!(files.url, "https://my-app.example/worker");
    let read_file = manifest.executor("read_file").await.unwrap().unwrap();
    assert_eq!(read_file.url, "https://my-app.example/read-file");
    assert_eq!(manifest.executor("model").await.unwrap(), None);
    let claude = manifest.llm("claude").await.unwrap().unwrap();
    assert_eq!(
        (claude.key.0.as_str(), claude.base_url.as_deref()),
        ("key", None)
    );
    assert!(format!("{claude:?}").contains(r#"key: "***""#));
    let opus = manifest.model("claude", "claude-opus-5-5").await.unwrap();
    assert_eq!(opus.context, Some(200_000));
    assert_eq!(opus.max_output, Some(128_000));
    let missing = manifest.llm("gpt").await.err().unwrap();
    assert_eq!(missing.to_string(), "the llm gpt needs OPENAI_API_KEY set");
}

#[test]
fn a_remote_executor_of_a_built_in_kind_or_a_remote_worker_named_default_is_refused() {
    let refused = |table: &str| {
        let text = format!(
            "database = \"s.db\"\nlisten = \"127.0.0.1:0\"\n\
             [llm.gpt]\nprovider = \"openai\"\n\
             [agent.default]\nllm = \"gpt\"\nmodel = \"gpt-5.1\"\n\
             [{table}]\nurl = \"http://localhost:1\"\n"
        );
        Config::parse(&text).err().unwrap().to_string()
    };

    for kind in ["model", "mcp", "files", "decide", "timer"] {
        let built_in = format!("executor {kind} is built in, so it can't be remote");
        assert_eq!(refused(&format!("executor.{kind}")), built_in);
    }
    let built_in = "worker default is built in, so it can't be remote";
    assert_eq!(refused("worker.default"), built_in);
}
