mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use substructure_agent::{
    Agent, AgentExecutor, Catalog, Config, Manifest, McpExecutor, McpServer, Profile, Provider,
};
use support::host::{MAX_TEXT_PART, blobs};
use support::{llm, mcp};
use tempfile::tempdir;

fn agent(mcp: &[&str]) -> Agent {
    Agent {
        system: "You help.".into(),
        mcp: mcp.iter().map(|name| name.to_string()).collect(),
        ..Agent::new("claude", "claude-opus-5-5")
    }
}

/// Model block `claude`, at a URL whose models nothing is built in for.
fn claude() -> Manifest {
    let llm = llm(Provider::Anthropic, "http://127.0.0.1:1/v1");
    Manifest {
        llms: HashMap::from([("claude".into(), llm)]),
        ..Manifest::default()
    }
}

/// Block `claude`, which says what `claude-opus-5-5` is.
fn opus() -> Manifest {
    let mut manifest = claude();
    let opus = Profile {
        context: Some(1_000_000),
        max_output: Some(128_000),
        ..Profile::default()
    };
    let claude = manifest.llms.get_mut("claude").unwrap();
    claude.models.insert("claude-opus-5-5".into(), opus);
    manifest
}

/// The default worker's config of `agent`, with `manifest`'s blocks and
/// servers.
async fn config_of(manifest: &Manifest, agent: &Agent, dir: &Path) -> Result<Config, String> {
    let mut manifest = manifest.clone();
    manifest.agents.insert("default".into(), agent.clone());
    let catalog: Arc<dyn Catalog> = Arc::new(manifest);
    let blobs = blobs(dir);
    let mcp = McpExecutor::new(catalog.clone(), blobs.clone(), MAX_TEXT_PART);
    let mcp = Arc::new(mcp);
    let reader = AgentExecutor { catalog, mcp };
    reader.read(&json!({"agent": "default"})).await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agents_tools_are_kept_by_name_whatever_order_its_servers_are_in() {
    let server = |url: String| McpServer::new(&url);
    let one = mcp::serve_tools(vec!["b".into(), "a".into()]).await;
    let two = mcp::serve_tools(vec!["d".into(), "c".into()]).await;
    let manifest = Manifest {
        mcp: HashMap::from([("one".into(), server(one)), ("two".into(), server(two))]),
        ..claude()
    };
    let dir = tempdir().unwrap();

    let (first, then) = (agent(&["one", "two"]), agent(&["two", "one"]));
    let config = config_of(&manifest, &first, dir.path()).await.unwrap();
    let names: Vec<&str> = config.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c", "d"]);
    let same = config_of(&manifest, &then, dir.path()).await.unwrap();
    assert_eq!(json!(config).to_string(), json!(same).to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn max_tokens_is_the_models_most_unless_the_agent_says() {
    let dir = tempdir().unwrap();
    let max_tokens = async |agent| {
        let config = config_of(&opus(), &agent, dir.path()).await;
        config.unwrap().max_tokens
    };

    assert_eq!(max_tokens(agent(&[])).await, Some(128_000));
    let brief = Agent {
        max_tokens: Some(8000),
        ..agent(&[])
    };
    assert_eq!(max_tokens(brief).await, Some(8000));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cache_ttl_the_model_does_not_take_is_refused() {
    let dir = tempdir().unwrap();
    let settings_of = async |agent: &Agent| config_of(&opus(), agent, dir.path()).await;
    let caching = |ttl: &str| Agent {
        cache_ttl: Some(ttl.into()),
        ..agent(&[])
    };

    let refused = settings_of(&caching("24h")).await;
    assert_eq!(
        refused,
        Err("claude-opus-5-5 takes cache_ttl 5m or 1h, not 24h".into())
    );
    let hour = settings_of(&caching("1h")).await.unwrap();
    assert_eq!(hour.cache_ttl.as_deref(), Some("1h"));
    let unset = settings_of(&agent(&[])).await.unwrap();
    assert_eq!(unset.cache_ttl, None);
}
