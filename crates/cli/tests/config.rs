use subs_v2::Config;
use substructure_agent::Provider;

const EXAMPLE: &str = r#"
database = "sessions.db"
listen = "127.0.0.1:7420"
default_agent = "assistant"

[llm.claude]
provider = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"

[llm.gpt]
provider = "openai"

[agent.assistant]
llm = "claude"
model = "claude-opus-5-5"
effort = "medium"
system_file = "prompt.md"
mcp = ["files"]

[mcp.files]
url = "http://localhost:8931/mcp"
headers = { authorization = "Bearer token" }
"#;

#[test]
fn the_example_parses() {
    let config = Config::parse(EXAMPLE).unwrap();

    assert_eq!(config.database.to_str(), Some("sessions.db"));
    assert_eq!(config.listen, "127.0.0.1:7420");
    assert_eq!(config.llm["claude"].provider, Provider::Anthropic);
    let agent = &config.agent[&config.default_agent];
    assert_eq!(agent.llm, "claude");
    assert_eq!(agent.mcp, ["files"]);
    assert_eq!(agent.effort.as_deref(), Some("medium"));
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
        "agent assistant uses llm opus, which is not defined"
    );
    assert_eq!(
        refused("mcp = [\"files\"]", "mcp = [\"files\", \"web\"]"),
        "agent assistant uses mcp web, which is not defined"
    );
    assert_eq!(
        refused("default_agent = \"assistant\"", "default_agent = \"coder\""),
        "default_agent coder is not defined"
    );
}

#[test]
fn only_the_llms_an_agent_uses_need_a_key() {
    let example = EXAMPLE.replace("system_file = \"prompt.md\"", "system = \"Be careful.\"");
    let config = Config::parse(&example).unwrap();
    let openai = |name: &str| (name == "OPENAI_API_KEY").then(|| "key".to_owned());
    let anthropic = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "key".to_owned());

    let Err(missing) = config.manifest(openai) else {
        panic!("a key for the wrong provider");
    };
    assert_eq!(
        missing.to_string(),
        "llm claude needs ANTHROPIC_API_KEY set"
    );
    let manifest = config.manifest(anthropic).unwrap();
    assert_eq!(manifest.llms.keys().collect::<Vec<_>>(), ["claude"]);
    assert_eq!(
        manifest.llms["claude"].base_url,
        "https://api.anthropic.com/v1"
    );
    assert_eq!(manifest.agents["assistant"].system, "Be careful.");
}
