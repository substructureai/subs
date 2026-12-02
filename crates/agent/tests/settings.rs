mod support;

use std::collections::HashMap;
use std::sync::Arc;

use actor_host::Blobs;

use serde_json::Value;
use substructure_agent::{Agent, Manifest, McpExecutor, McpServer, Settings, Tool, Toolbox};
use support::host::{MAX_TEXT_PART, blobs};
use support::{Memory, mcp};
use tempfile::tempdir;

fn agent(mcp: &[&str]) -> Agent {
    Agent {
        llm: "claude".into(),
        model: "claude-opus-5-5".into(),
        effort: None,
        system: "You help.".into(),
        mcp: mcp.iter().map(|name| name.to_string()).collect(),
        workers: Default::default(),
    }
}

fn tool(name: &str, schema: &str) -> Tool {
    Tool {
        name: name.into(),
        description: format!("Does {name}."),
        input_schema: serde_json::from_str::<Value>(schema).unwrap(),
        kind: "custom".into(),
        server: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_settings_have_one_hash_however_they_are_written() {
    let server = |url| McpServer {
        url,
        headers: Default::default(),
    };
    let one = mcp::serve_tools(vec!["b".into(), "a".into()]).await;
    let two = mcp::serve_tools(vec!["d".into(), "c".into()]).await;
    let manifest = Manifest {
        mcp: HashMap::from([("one".into(), server(one)), ("two".into(), server(two))]),
        ..Manifest::default()
    };
    let catalog = Arc::new(manifest);
    let dir = tempdir().unwrap();
    let mcp = McpExecutor::new(catalog.clone(), blobs(dir.path()), MAX_TEXT_PART);
    let toolbox = Toolbox::new(catalog, blobs(dir.path()), Arc::new(mcp));
    let hash = async |agent: &Agent, settings: &Settings| {
        toolbox.model_call(agent, settings).await.unwrap().settings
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
    let catalog = Arc::new(Manifest::default());
    let blobs = Arc::new(Memory::default());
    let mcp = McpExecutor::new(catalog.clone(), blobs.clone(), MAX_TEXT_PART);
    let toolbox = Toolbox::new(catalog, blobs.clone(), Arc::new(mcp));
    let agent = agent(&[]);
    let settings = toolbox.settings(&agent).await.unwrap();

    let first = toolbox.model_call(&agent, &settings).await.unwrap();
    blobs.wipe();
    let again = toolbox.model_call(&agent, &settings).await.unwrap();

    assert_eq!(first.settings, again.settings);
    assert!(blobs.get(&again.settings).await.unwrap().is_some());
}
