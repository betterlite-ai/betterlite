use super::DiscoveryError;
use crate::mcp::upstream_client::{ClientRequest, UpstreamClients};
use betterlite_core::api::mcp_client_resources::operations::McpResourceOperations as _;
use betterlite_core::api::mcp_client_resources::settings::ResourceSettings;
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, Prompt, ReadResourceResult, Resource, ResourceTemplate,
};
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::client::SessionClient;
use betterlite_mcp::credentials::hash_discovery_auth;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use std::future::Future;
use std::sync::Arc;
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, LocalPoolHandle, TaskTracker},
};
use tracing::{Instrument as _, dispatcher::get_default, instrument::WithSubscriber as _};
use url::Url;

pub trait ClientFactory: Send + Sync {
    type Client: Connection;
    fn skip_blocked_stdio(&self, server: &MCPServer, kind: &str) -> bool;
    fn create(
        &self,
        request: &mut ClientRequest<'_>,
        context: &mut McpContext,
    ) -> impl Future<Output = Result<Self::Client, DiscoveryError>> + Send;
}
pub trait Connection: Send + 'static {
    fn fingerprint(&self) -> Result<String, DiscoveryError>;
    fn list_prompts(self) -> impl Future<Output = Result<Vec<Prompt>, DiscoveryError>> + Send;
    fn list_resources(self) -> impl Future<Output = Result<Vec<Resource>, DiscoveryError>> + Send;
    fn list_templates(
        self,
    ) -> impl Future<Output = Result<Vec<ResourceTemplate>, DiscoveryError>> + Send;
    fn get_prompt(
        &mut self,
        request: GetPromptRequestParams,
    ) -> impl Future<Output = Result<GetPromptResult, DiscoveryError>> + Send;
    fn read_resource(
        &mut self,
        url: Url,
    ) -> impl Future<Output = Result<ReadResourceResult, DiscoveryError>> + Send;
}
pub struct LiveClients {
    pub upstream: Arc<UpstreamClients>,
    pub runtime: Arc<SdkRuntime>,
    pub tasks: TaskTracker,
    pub shutdown: CancellationToken,
    pub resources: ResourceSettings,
    pub local: LocalPoolHandle,
}
pub struct LiveConnection {
    client: SessionClient<SdkRuntime>,
    resources: ResourceSettings,
    local: LocalPoolHandle,
}
impl ClientFactory for LiveClients {
    type Client = LiveConnection;
    fn skip_blocked_stdio(&self, server: &MCPServer, kind: &str) -> bool {
        self.upstream.skip_blocked_stdio(server, kind)
    }
    async fn create(
        &self,
        request: &mut ClientRequest<'_>,
        context: &mut McpContext,
    ) -> Result<LiveConnection, DiscoveryError> {
        let prepared = self.upstream.create_client(request, context).await?;
        Ok(LiveConnection {
            client: SessionClient {
                runtime: Arc::clone(&self.runtime),
                auth: prepared.auth,
                settings: prepared.settings,
                tracker: self.tasks.clone(),
                caller_cancelled: self.shutdown.clone(),
                last_initialize_instructions: None,
            },
            resources: self.resources,
            local: self.local.clone(),
        })
    }
}
macro_rules! live_listings {
    ($($method:ident => $upstream:ident: $item:ty;)*) => {
        $(async fn $method(self) -> Result<Vec<$item>, DiscoveryError> {
            let Self { mut client, resources, local } = self;
            local_call(&local, move || async move {
                Ok(client.$upstream(&resources, true).await?)
            }).await
        })*
    };
}
impl Connection for LiveConnection {
    fn fingerprint(&self) -> Result<String, DiscoveryError> {
        let prepared = self.client.auth.prepare_request_auth()?;
        Ok(hash_discovery_auth(&prepared)?)
    }
    live_listings! {
        list_prompts => list_prompts: Prompt;
        list_resources => list_resources: Resource;
        list_templates => list_resource_templates: ResourceTemplate;
    }
    async fn get_prompt(
        &mut self,
        request: GetPromptRequestParams,
    ) -> Result<GetPromptResult, DiscoveryError> {
        Ok(self.client.get_prompt(request).await?)
    }
    async fn read_resource(&mut self, url: Url) -> Result<ReadResourceResult, DiscoveryError> {
        Ok(self.client.read_resource(url).await?)
    }
}

async fn local_call<Factory, Task, Output>(
    pool: &LocalPoolHandle,
    factory: Factory,
) -> Result<Output, DiscoveryError>
where
    Factory: FnOnce() -> Task + Send + 'static,
    Task: Future<Output = Result<Output, DiscoveryError>> + 'static,
    Output: Send + 'static,
{
    let span = tracing::Span::current();
    let dispatch = get_default(Clone::clone);
    let task = AbortOnDropHandle::new(
        pool.spawn_pinned(move || factory().instrument(span).with_subscriber(dispatch)),
    );
    task.await?
}

mod tests;
