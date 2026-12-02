use std::collections::HashMap;
use std::sync::Arc;

use actor_host::{Executor, Host, router};
use anyhow::Result;
use substructure_agent::{
    Api, MODEL, McpExecutor, ModelCall, ModelExecutor, Provider, TOOL, Worker,
};
use tokio::net::TcpListener;

use crate::Config;

/// Runs the sessions in the config's database, and serves them on
/// `listener` until it fails.
pub async fn serve(config: Config, api: Api, listener: TcpListener) -> Result<()> {
    let (mcp, tools) = McpExecutor::connect(config.connections()).await?;
    let agent = &config.agent;
    let template = ModelCall {
        provider: agent.provider,
        model: agent.model.clone(),
        system: agent.system()?,
        tools,
        max_tokens: None,
        effort: agent.effort.clone(),
        cache_key: None,
        cache_ttl: None,
    };
    let model = match agent.provider {
        Provider::Anthropic => ModelExecutor::new(Some(api), None),
        Provider::Openai => ModelExecutor::new(None, Some(api)),
    };
    let executors = HashMap::from([
        (MODEL.to_owned(), Arc::new(model) as Arc<dyn Executor>),
        (TOOL.to_owned(), Arc::new(mcp) as Arc<dyn Executor>),
    ]);
    let worker = Arc::new(Worker { template }) as Arc<dyn Executor>;
    let workers = HashMap::from([("default".to_owned(), worker)]);
    let host = Host::start(&config.database, executors, workers)?;
    tracing::info!(address = %listener.local_addr()?, "serving");
    axum::serve(listener, router(host)).await?;
    Ok(())
}
