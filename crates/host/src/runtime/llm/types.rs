use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;

use crate::protocol::{
    DeferToolsStrategy, ErrorCode, ErrorInfo, LlmResponse, PromptRequest, SessionOwner, StreamDelta,
};

#[async_trait]
pub trait LlmProviderTrait: Send + Sync {
    async fn resolve(&self, owner: &SessionOwner) -> Result<Arc<dyn LlmCallable>, String>;
}

#[async_trait]
pub trait LlmResolver: Send + Sync {
    async fn resolve(
        &self,
        llm: &str,
        owner: &SessionOwner,
    ) -> Result<Arc<dyn LlmCallable>, String>;

    fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Default)]
pub struct LlmProviderRegistry {
    providers: BTreeMap<String, Arc<dyn LlmProviderTrait>>,
}

impl LlmProviderRegistry {
    pub fn new(providers: BTreeMap<String, Arc<dyn LlmProviderTrait>>) -> Self {
        Self { providers }
    }
}

#[async_trait]
impl LlmResolver for LlmProviderRegistry {
    fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    async fn resolve(
        &self,
        llm: &str,
        owner: &SessionOwner,
    ) -> Result<Arc<dyn LlmCallable>, String> {
        match self.providers.get(llm) {
            Some(p) => p.resolve(owner).await,
            None => Err(format!(
                "no engine-run llm block `{llm}` — declared: {}",
                match self.providers.is_empty() {
                    true => "none".to_string(),
                    false => self
                        .providers
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                }
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CallContext<'a> {
    pub session_id: &'a str,
    pub tenant_id: &'a str,
    pub agent_id: &'a str,
    pub call_id: &'a str,
    pub attempt: u32,
    pub owner: &'a SessionOwner,
    pub defer_tools_strategy: DeferToolsStrategy,
}

#[async_trait]
pub trait LlmCallable: Send + Sync + 'static {
    async fn call(
        &self,
        request: &PromptRequest,
        ctx: &CallContext<'_>,
    ) -> Result<LlmResponse, LlmCallError>;

    async fn call_streaming(
        &self,
        request: &PromptRequest,
        ctx: &CallContext<'_>,
        _tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<LlmResponse, LlmCallError> {
        self.call(request, ctx).await
    }
}

#[derive(Debug, Clone)]
pub struct LlmCallError {
    pub error: ErrorInfo,
    pub retryable: bool,
}

impl LlmCallError {
    pub fn new(code: ErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            error: ErrorInfo::new(code, message),
            retryable,
        }
    }
}

impl From<crate::json::JsonParseError> for LlmCallError {
    fn from(e: crate::json::JsonParseError) -> Self {
        Self {
            error: ErrorInfo::from(e),
            retryable: false,
        }
    }
}
