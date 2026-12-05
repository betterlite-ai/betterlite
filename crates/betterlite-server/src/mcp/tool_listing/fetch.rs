use super::error::Failure;
use crate::mcp::upstream_client::PreparedClient;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::client::SessionClient;
use betterlite_mcp::client::tools::listing::list_tools;
use betterlite_mcp::tools::schemas::McpTool;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub struct FetchedTools {
    pub tools: Vec<McpTool>,
    pub instructions: Option<String>,
}

pub trait ToolFetcher: Sync {
    fn fetch(
        &self,
        client: PreparedClient,
        timeout: Duration,
    ) -> impl Future<Output = Result<FetchedTools, Failure>> + Send;
}

pub struct NativeFetcher {
    pub runtime: Arc<SdkRuntime>,
    pub tracker: TaskTracker,
    pub cancelled: CancellationToken,
}

impl ToolFetcher for NativeFetcher {
    async fn fetch(
        &self,
        prepared: PreparedClient,
        timeout: Duration,
    ) -> Result<FetchedTools, Failure> {
        let mut client = SessionClient {
            runtime: Arc::clone(&self.runtime),
            auth: prepared.auth,
            settings: prepared.settings,
            tracker: self.tracker.clone(),
            caller_cancelled: self.cancelled.clone(),
            last_initialize_instructions: None,
        };
        let tools = list_tools(&mut client, timeout, true).await?;
        Ok(FetchedTools {
            tools,
            instructions: client.last_initialize_instructions,
        })
    }
}

pub async fn fetch_tools<F: ToolFetcher>(
    fetcher: &F,
    client: PreparedClient,
    timeout: Duration,
) -> Result<FetchedTools, Failure> {
    let listed = tokio::time::timeout(timeout, fetcher.fetch(client, timeout)).await?;
    listed
}
