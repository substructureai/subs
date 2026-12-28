use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;
use subs::Config;
use substructure_agent::{
    Catalog, CodeMode, HttpHeader, Input, Models, Price, Profile, Provider, SecretSource, Subagent,
};

const EXAMPLE: &str = r#"
database = "sessions.db"
port = 7420
max_text_part = "32KB"
max_blob = "64MB"

[llm.claude]
provider = "anthropic"
http_headers = { "x-api-key" = { env = "CLAUDE_KEY" }, "HTTP-Referer" = "https://my-app.example" }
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
mcp = ["docs"]
max_attachment_in_context = 4096
attachments_dir = "uploads"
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
bearer_token = { env = "WORKER_KEY" }
timeout = "20s"

[executor.read_file]
url = "https://my-app.example/read-file"
http_headers = { "X-Region" = "west-7", "X-API-Key" = { file = "executor.key" } }

[mcp.docs]
url = "http://localhost:8931/mcp"
bearer_token = { file = "docs.key" }
http_headers = { "X-MCP-Readonly" = "true" }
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
const MINIMAL: &str = "database = \"s.db\"\nport = 0\n\
     [llm.gpt]\nprovider = \"openai\"\n\
     [agent.default]\nllm = \"gpt\"\nmodel = \"gpt-5.1\"\n";

/// Why the example, with its first `from` made `to`, is refused.
fn refused(from: &str, to: &str) -> String {
    let text = EXAMPLE.replacen(from, to, 1);
    Config::parse(&text).err().unwrap().to_string()
}

/// The variables the example's secrets are read from.
fn env(name: &str) -> Option<String> {
    let value = match name {
        "CLAUDE_KEY" => "key",
        "WORKER_KEY" => "w1",
        _ => return None,
    };
    Some(value.into())
}

/// A secret read from variable `name`.
fn from_env(name: &str) -> SecretSource {
    SecretSource {
        env: Some(name.into()),
        file: None,
    }
}

/// A secret read from file `name`.
fn from_file(name: &str) -> SecretSource {
    SecretSource {
        env: None,
        file: Some(name.into()),
    }
}

/// The example, in a directory with its prompt and key files.
fn example() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("prompt.md"), "You help.").unwrap();
    std::fs::write(dir.path().join("docs.key"), "k1\n").unwrap();
    std::fs::write(dir.path().join("executor.key"), "e1").unwrap();
    std::fs::write(dir.path().join("subs.toml"), EXAMPLE).unwrap();
    let config = Config::read(&dir.path().join("subs.toml")).unwrap();
    (dir, config)
}

#[test]
fn the_example_parses() {
    let (_dir, config) = example();

    assert_eq!(config.database.to_str(), Some("sessions.db"));
    assert_eq!((config.host.as_str(), config.port), ("127.0.0.1", 7420));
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
    assert_eq!(agent.mcp.as_deref(), Some(&["docs".to_owned()][..]));
    assert_eq!(agent.effort.as_deref(), Some("medium"));
    assert_eq!(agent.max_tokens, Some(16000));
    assert_eq!(agent.cache_ttl.as_deref(), Some("1h"));
    let limit = agent.max_attachment_in_context;
    assert_eq!((limit, agent.max_depth), (Some(4096), Some(3)));
    assert_eq!(agent.attachments_dir.as_deref(), Some("uploads"));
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
    assert_eq!(worker.bearer_token, Some(from_env("WORKER_KEY")));
    assert_eq!(worker.timeout, Duration::from_secs(20));
    let read_file = &config.executor["read_file"];
    assert_eq!(read_file.url, "https://my-app.example/read-file");
    let region = HttpHeader::Text("west-7".into());
    assert_eq!(read_file.http_headers["X-Region"], region);
    let key = HttpHeader::Secret(from_file("executor.key"));
    assert_eq!(read_file.http_headers["X-API-Key"], key);
    assert_eq!(read_file.timeout, Duration::from_secs(600));
    let shown = format!("{read_file:?}");
    assert!(!shown.contains("west-7"), "{shown}");
    let files = &config.mcp["docs"];
    assert_eq!(files.url, "http://localhost:8931/mcp");
    assert_eq!(files.bearer_token, Some(from_file("docs.key")));
    assert!(files.headers.0.is_empty());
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
    let known = Models::built_in().profile(local, "qwen3-coder");
    assert_eq!(known, local.models["qwen3-coder"]);
    let bytes = Config::parse(&EXAMPLE.replacen("\"1MB\"", "1048576", 1)).unwrap();
    assert_eq!(bytes.llm["claude"].models["claude-opus-5-5"], *opus);
}

#[test]
fn unwritten_settings_are_the_usual_ones() {
    let plain = Config::parse(&format!(
        "{MINIMAL}[mcp.docs]\nurl = \"http://localhost:8931/mcp\"\n\
         [worker.files]\nurl = \"http://localhost:8932/worker\"\n"
    ))
    .unwrap();

    assert_eq!((plain.max_text_part, plain.max_blob), (16 << 10, 32 << 20));
    let gpt = &plain.llm["gpt"];
    let usual = (3, Duration::from_secs(60), Duration::from_secs(300));
    assert_eq!((gpt.retries, gpt.max_retry_wait, gpt.stream_timeout), usual);
    assert_eq!(plain.mcp["docs"].timeout, Duration::from_secs(10));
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
    let headers = refused(
        "bearer_token = { file = \"docs.key\" }",
        "headers = { authorization = \"Bearer k\" }",
    );
    assert!(headers.contains("unknown field `headers`"), "{headers}");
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
        refused("mcp = [\"docs\"]", "mcp = [\"docs\", \"web\"]"),
        "agent default uses mcp web, which is not defined"
    );
    assert_eq!(
        refused("mcp = [\"docs\"]", "volumes = [\"shop\"]"),
        "agent default uses volume shop, which is not defined"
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
        refused(
            "{ env = \"CLAUDE_KEY\" }",
            "{ env = \"CLAUDE_KEY\", file = \"key\" }"
        ),
        "llm claude's x-api-key header is {env = NAME} or {file = PATH}"
    );
    assert_eq!(
        refused("{ file = \"docs.key\" }", "{}"),
        "mcp docs's bearer_token is {env = NAME} or {file = PATH}"
    );
    assert_eq!(
        refused(
            "{ file = \"executor.key\" }",
            "{ env = \"KEY\", file = \"executor.key\" }"
        ),
        "executor read_file's X-API-Key header is {env = NAME} or {file = PATH}"
    );
    assert_eq!(
        refused("\"X-MCP-Readonly\"", "\"Authorization\""),
        "mcp docs's Authorization header is sent with its key"
    );
    assert_eq!(
        refused("effort = \"medium\"", "system = \"You help.\""),
        "agent default has both system and system_file"
    );
}

#[test]
fn code_mode_is_on_with_the_usual_limits_or_those_written() {
    let codemode = |value: &str| {
        let text = format!("{MINIMAL}codemode = {value}\n");
        Config::parse(&text).map(|config| config.agent["default"].agent.codemode.clone())
    };
    assert_eq!(codemode("true").unwrap(), Some(CodeMode::default()));
    assert_eq!(codemode("false").unwrap(), None);
    let written = codemode("{ timeout = \"5s\", max_heap = \"8MB\", max_tool_calls = 50 }");
    let limits = CodeMode {
        timeout: 5000,
        max_heap: 8 << 20,
        max_tool_calls: 50,
        ..CodeMode::default()
    };
    assert_eq!(written.unwrap(), Some(limits));
    let wrong = codemode("{ max_calls = 50 }").unwrap_err().to_string();
    assert!(wrong.contains("unknown field `max_calls`"), "{wrong}");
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
    let mut manifest = config.manifest(env).unwrap();
    manifest.models = Models::built_in();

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
    assert_eq!((&claude.key, claude.base_url.as_deref()), (&None, None));
    let opus = manifest
        .model("local", "claude", "claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(opus.context, Some(200_000));
    assert_eq!(opus.max_output, Some(128_000));
    let missing = manifest.llm("local", "gpt").await.err().unwrap();
    assert_eq!(missing.to_string(), "the llm gpt needs OPENAI_API_KEY set");
    let sent = |headers: &[(&str, &str)]| {
        let headers = headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()));
        headers.collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(
        claude.headers.0,
        sent(&[
            ("HTTP-Referer", "https://my-app.example"),
            ("x-api-key", "key")
        ])
    );
    let worker = manifest.worker("local", "files").await.unwrap().unwrap();
    assert_eq!(worker.headers.0, sent(&[("authorization", "Bearer w1")]));
    assert_eq!(
        read_file.headers.0,
        sent(&[("X-API-Key", "e1"), ("X-Region", "west-7")])
    );
    let files = manifest.mcp("local", "docs").await.unwrap().unwrap();
    assert_eq!(
        files.headers.0,
        sent(&[("X-MCP-Readonly", "true"), ("authorization", "Bearer k1")])
    );
    let shown = format!("{claude:?} {worker:?} {read_file:?} {files:?}");
    for secret in ["key", "w1", "e1", "k1"] {
        assert!(!shown.contains(&format!("\"{secret}\"")), "{shown}");
    }
}

#[tokio::test]
async fn a_model_block_sends_its_providers_usual_key_unless_its_headers_send_one() {
    let (dir, config) = example();
    let usual = |name: &str| match name {
        "OPENAI_API_KEY" => Some("o1".into()),
        _ => env(name),
    };
    let manifest = config.manifest(usual).unwrap();
    let gpt = manifest.llm("local", "gpt").await.unwrap().unwrap();
    assert_eq!(gpt.key.as_ref().map(|key| key.0.as_str()), Some("o1"));
    assert!(gpt.headers.0.is_empty());
    assert!(format!("{gpt:?}").contains(r#"key: Some("***")"#));

    let text = EXAMPLE.replacen("\"x-api-key\" = { env = \"CLAUDE_KEY\" }, ", "", 1);
    let text = text.replacen(
        "provider = \"anthropic\"",
        "provider = \"anthropic\"\nbearer_token = { env = \"CLAUDE_KEY\" }",
        1,
    );
    let mut config = Config::parse(&text).unwrap();
    config.dir = dir.path().to_owned();
    let manifest = config.manifest(env).unwrap();
    let claude = manifest.llm("local", "claude").await.unwrap().unwrap();
    assert_eq!(claude.key, None);
    assert_eq!(claude.headers.0["authorization"], "Bearer key");
}

#[test]
fn the_api_key_is_read_from_env_or_a_file_and_the_server_stops_without_it() {
    let keyed = |source: &str| {
        let line = format!("port = 7420\nhost = \"0.0.0.0\"\napi_key = {source}");
        EXAMPLE.replacen("port = 7420", &line, 1)
    };
    let config = Config::parse(&keyed("{ env = \"SUBS_API_KEY\" }")).unwrap();
    assert_eq!(config.host, "0.0.0.0");
    let key = |value: Option<&str>| config.keys(|_| value.map(str::to_owned));
    assert_eq!(key(Some(" k1\n")).unwrap().api_key.unwrap().0, "k1");
    let missing = key(None).err().unwrap().to_string();
    assert_eq!(missing, "the api_key needs SUBS_API_KEY set");
    let unkeyed = Config::parse(EXAMPLE).unwrap();
    assert!(unkeyed.keys(|_| None).unwrap().api_key.is_none());
    let both = keyed("{ env = \"SUBS_API_KEY\", file = \"k\" }");
    let both = Config::parse(&both).err().unwrap().to_string();
    assert_eq!(
        both,
        "the config's api_key is {env = NAME} or {file = PATH}"
    );
}

#[tokio::test]
async fn a_secret_that_cant_be_read_makes_a_model_block_or_server_unusable_and_stops_a_worker() {
    let (dir, config) = example();
    let empty = |name: &str| match name {
        "CLAUDE_KEY" => Some(" \n".into()),
        _ => env(name),
    };
    let manifest = config.manifest(empty).unwrap();
    let claude = manifest.llm("local", "claude").await.err().unwrap();
    assert_eq!(claude, "the llm claude needs CLAUDE_KEY set");

    std::fs::remove_file(dir.path().join("docs.key")).unwrap();
    let manifest = config.manifest(env).unwrap();
    let files = manifest.mcp("local", "docs").await.err().unwrap();
    let path = dir.path().join("docs.key");
    let unread = format!("the mcp server docs can't read {}: ", path.display());
    assert!(files.starts_with(&unread), "{files}");

    std::fs::write(dir.path().join("executor.key"), "\n").unwrap();
    let stopped = config.manifest(env).err().unwrap().to_string();
    let path = dir.path().join("executor.key");
    let empty = format!(
        "the executor read_file needs a secret in {}",
        path.display()
    );
    assert_eq!(stopped, empty);

    let stopped = config.manifest(|_| None).err().unwrap().to_string();
    assert_eq!(stopped, "the worker files needs WORKER_KEY set");
}

#[tokio::test]
async fn a_volume_is_a_url_with_a_ref_and_its_key_is_only_sent() {
    let (dir, _) = example();
    let file = dir.path().join("subs.toml");
    let volume = |settings: &str| {
        let text = EXAMPLE.replace("mcp = [\"docs\"]", "mcp = [\"docs\"]\nvolumes = [\"shop\"]");
        std::fs::write(&file, text + "\n[volume.shop]\n" + settings).unwrap();
        Config::read(&file)
    };
    let url = "url = \"https://api.github.com/repos/acme/shop/tarball/{ref}\"\n";
    let keyed = "description = \"The shop.\"\nbearer_token = { env = \"SHOP_KEY\" }\n";
    let config = volume(&format!("{url}{keyed}")).unwrap();
    let env = |name: &str| (name != "SHOP_KEY").then(|| "key".to_owned());
    let unset = config.manifest(env).unwrap();
    let unset = unset.volume("local", "shop").await.err().unwrap();
    assert_eq!(unset, "the volume shop needs SHOP_KEY set");
    let manifest = config.manifest(|_| Some("v1".into())).unwrap();
    let shop = manifest.volume("local", "shop").await.unwrap().unwrap();
    assert_eq!(shop.description.as_deref(), Some("The shop."));
    let key = [("authorization".to_owned(), "Bearer v1".to_owned())];
    assert_eq!(shop.headers.0, key.into());
    assert!(!format!("{shop:?}").contains("v1"));

    let refused = |settings: &str| format!("{:#}", volume(settings).err().unwrap());
    let wrong = [
        (keyed.to_owned(), "missing field `url`"),
        (url.replace("{ref}", "main"), "{ref}"),
        (url.replace("https", "ftp"), "http"),
        (format!("{url}path = \"shop\"\n"), "unknown field `path`"),
    ];
    for (settings, why) in wrong {
        let refused = refused(&settings);
        assert!(refused.contains(why), "{refused}");
    }
}

#[test]
fn a_remote_executor_of_a_built_in_kind_or_a_remote_worker_named_default_is_refused() {
    let remote = |table: &str| {
        let text = format!("{MINIMAL}[{table}]\nurl = \"http://localhost:1\"\n");
        Config::parse(&text).err().unwrap().to_string()
    };

    for kind in ["model", "mcp", "decide", "timer", "branch"] {
        let built_in = format!("executor {kind} is built in, so it can't be remote");
        assert_eq!(remote(&format!("executor.{kind}")), built_in);
    }
    let built_in = "worker default is built in, so it can't be remote";
    assert_eq!(remote("worker.default"), built_in);
}

#[test]
fn signing_in_takes_a_public_url_and_a_token_key_of_32_bytes() {
    let with = |lines: &str| EXAMPLE.replacen("port = 7420", &format!("port = 7420\n{lines}"), 1);
    let signs_in = "public_url = \"https://subs.example\"\n\
        token_key = { env = \"SUBS_TOKEN_KEY\" }\n\
        return_to = \"https://app.example/done\"";
    let config = Config::parse(&with(signs_in)).unwrap();
    let key = |value: Vec<u8>| config.keys(|_| Some(STANDARD.encode(&value)));

    assert_eq!(key(vec![7; 32]).unwrap().token_key, Some([7; 32]));
    assert_eq!(
        key(vec![7; 16]).err().unwrap().to_string(),
        "the token_key is 32 bytes in base64, such as `openssl rand -base64 32` makes"
    );
    let refused = |lines: &str| Config::parse(&with(lines)).err().unwrap().to_string();
    let alone = refused("public_url = \"https://subs.example\"");
    assert_eq!(alone, "public_url and token_key go together");
    let ftp = refused("public_url = \"ftp://subs.example\"\ntoken_key = { env = \"K\" }");
    assert_eq!(ftp, "the config's public_url is an http or https URL");
    let back = refused("return_to = \"https://app.example/done\"");
    assert_eq!(back, "return_to needs public_url and token_key");
}

#[tokio::test]
async fn a_server_signs_in_as_its_app_whose_secret_is_read_when_used() {
    let (dir, _) = example();
    let github = "[mcp.github]\nurl = \"https://api.githubcopilot.com/mcp/\"\n\
        oauth = { client_id = \"Iv1.app\", client_secret = { env = \"GITHUB_SECRET\" } }\n";
    let mut config = Config::parse(&format!("{EXAMPLE}\n{github}")).unwrap();
    config.dir = dir.path().to_owned();
    let secret = |name: &str| match name {
        "GITHUB_SECRET" => Some("s1".into()),
        _ => env(name),
    };

    let manifest = config.manifest(secret).unwrap();
    let app = manifest
        .mcp("local", "github")
        .await
        .unwrap()
        .unwrap()
        .oauth;
    let app = app.unwrap();
    assert_eq!(app.client_id, "Iv1.app");
    assert_eq!(app.secret.unwrap().0, "s1");
    let unread = config.manifest(env).unwrap();
    let unread = unread.mcp("local", "github").await.err().unwrap();
    assert_eq!(unread, "the mcp server github needs GITHUB_SECRET set");
}

#[tokio::test]
async fn a_toolset_names_defined_servers_and_volumes_and_allows_destructive_tools_if_it_says_so() {
    let text = |docs: &str, agent: &str| {
        format!(
            "database = \"s.db\"\nport = 1\n[mcp.fs]\nurl = \"http://fs\"\n[volume.shop]\n\
             url = \"http://shop/{{ref}}\"\n[toolset.docs]\n{docs}\n[agent.a]\n{agent}"
        )
    };
    let docs = "mcp = [\"fs\"]\nvolumes = [\"shop\"]";
    let config = Config::parse(&text(docs, "toolsets = [\"docs\"]")).unwrap();

    let manifest = config.manifest(|_| None).unwrap();
    let toolset = manifest.toolset("local", "docs").await.unwrap().unwrap();
    let agent = manifest.agent("local", "a").await.unwrap().unwrap();

    assert_eq!(
        (&toolset.mcp[..], &toolset.volumes[..]),
        (&["fs".into()][..], &["shop".into()][..])
    );
    assert!(!toolset.allow_destructive);
    assert_eq!(agent.toolsets, Some(vec!["docs".into()]));
    let alone = "database = \"s.db\"\nport = 1\n[toolset.docs]";
    assert!(Config::parse(alone).is_ok());
    for (docs, agent, why) in [
        (
            "mcp = [\"x\"]",
            "",
            "toolset docs uses mcp x, which is not defined",
        ),
        (
            "volumes = [\"x\"]",
            "",
            "toolset docs uses volume x, which is not defined",
        ),
        (
            "",
            "toolsets = [\"x\"]",
            "agent a uses toolset x, which is not defined",
        ),
    ] {
        let refused = Config::parse(&text(docs, agent)).unwrap_err();
        assert_eq!(refused.to_string(), why);
    }
}

#[test]
fn an_agents_system_text_may_be_in_several_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shared.md"), "Be brief.\n").unwrap();
    std::fs::write(dir.path().join("prompt.md"), "You help.\n").unwrap();
    let system = |files: &str| {
        let text = format!("{MINIMAL}system_file = {files}\n");
        let mut config = Config::parse(&text).unwrap();
        config.dir = dir.path().to_owned();
        let manifest = config.manifest(|_| Some("v1".into()));
        manifest.map(|manifest| manifest.agents["default"].system.clone())
    };
    let both = system("[\"shared.md\", \"prompt.md\"]").unwrap();
    assert_eq!(both.as_deref(), Some("Be brief.\n\nYou help."));
    let one = system("\"prompt.md\"").unwrap();
    assert_eq!(one.as_deref(), Some("You help."));
    assert!(system("[\"shared.md\", \"missing.md\"]").is_err());
}

#[test]
fn a_login_needs_the_api_key_and_a_public_url_and_is_over_https() {
    let config = |top: &str, issuer: &str, uri: &str| {
        Config::parse(&format!(
            r#"database = "s.db"
port = 1
{top}
[login]
issuer = "{issuer}"
client_id = "id"
client_secret = {{ env = "SECRET" }}
allow = ["Ana@Acme.dev"]
redirect_uris = ["{uri}"]
"#
        ))
    };
    let why = |config: anyhow::Result<Config>| config.unwrap_err().to_string();
    let (issuer, uri) = (
        "https://accounts.example.com",
        "https://claude.example/callback",
    );
    let url = "public_url = \"https://subs.example.com\"\ntoken_key = { env = \"T\" }\n";
    let key = "api_key = { env = \"K\" }\n";
    let whole = format!("{url}{key}");

    let login = config(&whole, issuer, uri).unwrap().login.unwrap();
    assert_eq!(login.allow, ["ana@acme.dev"]);
    let needs = "login needs api_key, and a public_url with no path";
    let under = whole.replace(".com", ".com/subs");
    for top in [url, key, &under] {
        assert_eq!(why(config(top, issuer, uri)), needs);
    }
    assert_eq!(
        why(config(&whole, "http://accounts.example.com", uri)),
        "login's issuer is an https URL"
    );
    assert_eq!(
        why(config(&whole, issuer, "http://claude.example/callback")),
        "login's redirect_uris are https URLs, not http://claude.example/callback"
    );
}
