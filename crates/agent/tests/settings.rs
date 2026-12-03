mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use actor_host::Blobs;

use substructure_agent::{Agent, Manifest, McpServer, Profile, Provider, Settings, Tool, Toolbox};
use support::host::{blobs, toolbox};
use support::{Memory, llm, mcp};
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

/// A toolbox on block `claude`, which says what `claude-opus-5-5` is.
fn opus(dir: &Path) -> Toolbox {
    let mut manifest = claude();
    let opus = Profile {
        context: Some(1_000_000),
        max_output: Some(128_000),
        ..Profile::default()
    };
    let claude = manifest.llms.get_mut("claude").unwrap();
    claude.models.insert("claude-opus-5-5".into(), opus);
    toolbox(Arc::new(manifest), blobs(dir))
}

/// `agent`'s settings on its model's profile.
async fn settings_of(toolbox: &Toolbox, agent: &Agent) -> Result<Settings, String> {
    let profile = toolbox.profile(agent).await?;
    toolbox.settings(agent, &profile).await
}

fn tool(name: &str, schema: &str) -> Tool {
    let schema = serde_json::from_str(schema).unwrap();
    Tool::new(name, format!("Does {name}."), schema, "custom")
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_settings_have_one_hash_however_they_are_written() {
    let server = |url| McpServer {
        url,
        headers: Default::default(),
        timeout: Duration::from_secs(10),
    };
    let one = mcp::serve_tools(vec!["b".into(), "a".into()]).await;
    let two = mcp::serve_tools(vec!["d".into(), "c".into()]).await;
    let manifest = Manifest {
        mcp: HashMap::from([("one".into(), server(one)), ("two".into(), server(two))]),
        ..claude()
    };
    let dir = tempdir().unwrap();
    let toolbox = toolbox(Arc::new(manifest), blobs(dir.path()));
    let hash = async |agent: &Agent, settings: &Settings| {
        let call = toolbox.model_call(agent, settings, "session").await;
        call.unwrap().settings
    };

    let (first, then) = (agent(&["one", "two"]), agent(&["two", "one"]));
    let settings = settings_of(&toolbox, &first).await.unwrap();
    let names: Vec<&str> = settings.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c", "d"]);
    let same = settings_of(&toolbox, &then).await.unwrap();
    assert_eq!(hash(&first, &settings).await, hash(&then, &same).await);

    let written = Settings {
        tools: vec![
            tool(
                "x",
                r#"{"type": "object", "properties": {"a": {}, "b": {}}}"#,
            ),
            tool("y", r#"{"type": "object"}"#),
        ],
        ..settings.clone()
    };
    let rewritten = Settings {
        tools: vec![
            tool("y", r#"{"type": "object"}"#),
            tool(
                "x",
                r#"{"properties": {"b": {}, "a": {}}, "type": "object"}"#,
            ),
        ],
        ..settings
    };
    assert_eq!(written.bytes(), rewritten.bytes());
    assert_eq!(hash(&first, &written).await, hash(&first, &rewritten).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_are_stored_again_after_the_store_loses_them() {
    let blobs = Arc::new(Memory::default());
    let toolbox = toolbox(Arc::new(claude()), blobs.clone());
    let agent = agent(&[]);
    let settings = settings_of(&toolbox, &agent).await.unwrap();

    let first = toolbox
        .model_call(&agent, &settings, "session")
        .await
        .unwrap();
    blobs.wipe();
    let again = toolbox
        .model_call(&agent, &settings, "session")
        .await
        .unwrap();

    assert_eq!(first.settings, again.settings);
    assert!(blobs.get(&again.settings).await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn max_tokens_is_the_models_most_unless_the_agent_says() {
    let dir = tempdir().unwrap();
    let toolbox = opus(dir.path());
    let max_tokens = async |agent| settings_of(&toolbox, &agent).await.unwrap().max_tokens;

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
    let toolbox = opus(dir.path());
    let caching = |ttl: &str| Agent {
        cache_ttl: Some(ttl.into()),
        ..agent(&[])
    };

    let refused = settings_of(&toolbox, &caching("24h")).await;
    assert_eq!(
        refused,
        Err("claude-opus-5-5 takes cache_ttl 5m or 1h, not 24h".into())
    );
    let hour = settings_of(&toolbox, &caching("1h")).await.unwrap();
    assert_eq!(hour.cache_ttl.as_deref(), Some("1h"));
    let unset = settings_of(&toolbox, &agent(&[])).await.unwrap();
    assert_eq!(unset.cache_ttl, None);
}
