mod support;

use std::sync::Arc;

use serde_json::Value;
use substructure::{Action, BRANCH, Command, NewCall, NodeId};
use substructure_host::{Executors, Host};
use support::*;
use tempfile::tempdir;

/// Sends a request to `branch` and answers its decision by appending
/// `nodes`.
async fn turn(host: &Arc<Host>, branch: &str, nodes: &[NodeId]) {
    let request = NewCall {
        id: format!("{branch} turn").as_str().into(),
        branch: branch.into(),
        ..call(BRANCH)
    };
    act(host, branch, Action::Send(request)).await;
    let opened = host.branch(SESSION, &branch.into()).await.unwrap();
    let call = opened.unwrap().decision.unwrap().id;
    let append = |node: &NodeId| Action::Append {
        node: node.clone(),
        body: Value::Null,
    };
    let actions = nodes.iter().map(append).collect();
    let decide = Command::Decide {
        call,
        actions,
        state: None,
    };
    host.apply(SESSION, &branch.into(), decide).await.unwrap();
}

async fn path(host: &Arc<Host>, tip: &NodeId) -> Vec<NodeId> {
    let path = host.path(SESSION, tip).await.unwrap();
    path.into_iter().map(|node| node.id).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deep_path_reads_back_and_a_small_branch_grows_beside_a_long_history() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new());
    let deep: Vec<NodeId> = (0..3000).map(|n| n.to_string().as_str().into()).collect();
    act(&host, "main", fork("main")).await;
    turn(&host, "main", &deep).await;
    act(&host, "side", fork("side")).await;

    turn(&host, "side", &["small".into()]).await;

    assert_eq!(path(&host, deep.last().unwrap()).await, deep);
    assert_eq!(path(&host, &"small".into()).await, ["small".into()]);
}
