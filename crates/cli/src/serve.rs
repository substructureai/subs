use std::collections::HashMap;
use std::sync::Arc;

use actor_host::{Executor, Host, router};
use anyhow::Result;
use substructure_agent::{Llm, MODEL, McpExecutor, ModelExecutor, TOOL, Worker};
use tokio::net::TcpListener;

use crate::Config;

/// Runs the sessions in the config's database on the model blocks `llms`,
/// and serves them on `listener` until it fails. Each agent is the worker
/// of its name.
pub async fn serve(
    config: Config,
    llms: HashMap<String, Llm>,
    listener: TcpListener,
) -> Result<()> {
    let (mcp, tools) = McpExecutor::connect(config.connections()).await?;
    let mut workers = HashMap::new();
    for (name, agent) in &config.agent {
        let servers = agent
            .mcp
            .iter()
            .map(|mcp| (mcp.clone(), tools[mcp].clone()));
        let worker = Worker::new(config.template(name)?, servers.collect())?;
        workers.insert(name.clone(), Arc::new(worker) as Arc<dyn Executor>);
    }
    let executors = HashMap::from([
        (
            MODEL.to_owned(),
            Arc::new(ModelExecutor::new(llms)) as Arc<dyn Executor>,
        ),
        (TOOL.to_owned(), Arc::new(mcp) as Arc<dyn Executor>),
    ]);
    let host = Host::start(&config.database, executors, workers)?;
    tracing::info!(address = %listener.local_addr()?, "serving");
    axum::serve(listener, router(host)).await?;
    Ok(())
}
