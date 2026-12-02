use subs_v2::Config;
use substructure_agent::Provider;

const EXAMPLE: &str = r#"
database = "sessions.db"
listen = "127.0.0.1:7420"

[agent]
provider = "anthropic"
model = "claude-opus-5-5"
effort = "medium"
system = "You are a careful engineer."

[[mcp]]
name = "files"
url = "http://localhost:8931/mcp"
headers = { authorization = "Bearer token" }
"#;

#[test]
fn the_example_parses() {
    let config = Config::parse(EXAMPLE).unwrap();

    assert_eq!(config.database.to_str(), Some("sessions.db"));
    assert_eq!(config.listen, "127.0.0.1:7420");
    assert_eq!(config.agent.provider, Provider::Anthropic);
    assert_eq!(config.agent.effort.as_deref(), Some("medium"));
    assert_eq!(
        config.agent.system().unwrap(),
        "You are a careful engineer."
    );
    let connections = config.connections();
    assert_eq!(connections[0].url, "http://localhost:8931/mcp");
    assert_eq!(
        connections[0].headers,
        [("authorization".to_owned(), "Bearer token".to_owned())]
    );
}

#[test]
fn only_the_agents_provider_needs_a_key() {
    let config = Config::parse(EXAMPLE).unwrap();
    let openai = |name: &str| (name == "OPENAI_API_KEY").then(|| "key".to_owned());
    let anthropic = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "key".to_owned());

    let Err(missing) = config.api(openai) else {
        panic!("a key for the wrong provider");
    };
    assert_eq!(
        missing.to_string(),
        "the agent's provider needs ANTHROPIC_API_KEY set"
    );
    let api = config.api(anthropic).unwrap();
    assert_eq!(api.base_url, "https://api.anthropic.com/v1");
}
