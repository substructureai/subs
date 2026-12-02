mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use actor_host::Blobs;

use serde_json::{Value, json};
use substructure_agent::{Agent, Llm, Manifest, McpServer, Provider, Settings, Tool, Toolbox};
use support::host::{blobs, toolbox};
use support::provider::serve_models;
use support::{Memory, mcp};
use tempfile::tempdir;

fn agent(mcp: &[&str]) -> Agent {
    Agent {
        llm: "claude".into(),
        model: "claude-opus-5-5".into(),
        description: None,
        effort: None,
        system: "You help.".into(),
        max_tokens: None,
        cache_ttl: None,
        mcp: mcp.iter().map(|name| name.to_string()).collect(),
        subagents: Vec::new(),
        worker: "default".into(),
        workers: Default::default(),
    }
}

/// Model block `claude`, on a provider that knows `models`.
async fn claude_knowing(models: Vec<Value>) -> Manifest {
    let llm = Llm {
        base_url: Some(serve_models(Vec::new(), models).await.url),
        ..Llm::new(Provider::Anthropic)
    };
    Manifest {
        llms: HashMap::from([("claude".into(), llm)]),
        ..Manifest::default()
    }
}

/// Model block `claude`, on a provider that knows no models.
async fn claude() -> Manifest {
    claude_knowing(Vec::new()).await
}

/// A toolbox on block `claude`, which knows `claude-opus-5-5`.
async fn opus(dir: &Path) -> Toolbox {
    let opus =
        json!({"id": "claude-opus-5-5", "max_input_tokens": 1_000_000, "max_tokens": 128_000});
    toolbox(Arc::new(claude_knowing(vec![opus]).await), blobs(dir))
}

fn tool(name: &str, schema: &str) -> Tool {
    Tool {
        name: name.into(),
        description: format!("Does {name}."),
        input_schema: serde_json::from_str::<Value>(schema).unwrap(),
        kind: "custom".into(),
        server: None,
        subagents: Vec::new(),
    }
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
        ..claude().await
    };
    let dir = tempdir().unwrap();
    let toolbox = toolbox(Arc::new(manifest), blobs(dir.path()));
    let hash = async |agent: &Agent, settings: &Settings| {
        let call = toolbox.model_call(agent, settings, None).await;
        call.unwrap().settings
    };

    let (first, then) = (agent(&["one", "two"]), agent(&["two", "one"]));
    let settings = toolbox.settings(&first).await.unwrap();
    let names: Vec<&str> = settings.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c", "d"]);
    let same = toolbox.settings(&then).await.unwrap();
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
    let toolbox = toolbox(Arc::new(claude().await), blobs.clone());
    let agent = agent(&[]);
    let settings = toolbox.settings(&agent).await.unwrap();

    let first = toolbox.model_call(&agent, &settings, None).await.unwrap();
    blobs.wipe();
    let again = toolbox.model_call(&agent, &settings, None).await.unwrap();

    assert_eq!(first.settings, again.settings);
    assert!(blobs.get(&again.settings).await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn max_tokens_is_the_models_most_unless_the_agent_says() {
    let dir = tempdir().unwrap();
    let toolbox = opus(dir.path()).await;
    let max_tokens = async |agent| toolbox.settings(&agent).await.unwrap().max_tokens;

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
    let toolbox = opus(dir.path()).await;
    let caching = |ttl: &str| Agent {
        cache_ttl: Some(ttl.into()),
        ..agent(&[])
    };

    let refused = toolbox.settings(&caching("24h")).await;
    assert_eq!(
        refused,
        Err("claude-opus-5-5 takes cache_ttl 5m or 1h, not 24h".into())
    );
    let hour = toolbox.settings(&caching("1h")).await.unwrap();
    assert_eq!(hour.cache_ttl.as_deref(), Some("1h"));
    let unset = toolbox.settings(&agent(&[])).await.unwrap();
    assert_eq!(unset.cache_ttl, None);
}
