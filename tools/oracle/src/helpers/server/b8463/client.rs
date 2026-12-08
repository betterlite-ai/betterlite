use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, Prompt, ReadResourceResult, Resource, ResourceTemplate,
};
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::upstream_client::ClientRequest;
use betterlite_server_mcp::mcp::upstream_discovery::{
    DiscoveryError,
    client::{ClientFactory, Connection},
};
use std::future::{Future, ready};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use url::Url;

#[derive(Clone)]
pub(super) struct Replay {
    pub calls: Arc<AtomicUsize>,
    pub fail: bool,
}
impl ClientFactory for Replay {
    type Client = Self;
    fn skip_blocked_stdio(&self, _server: &MCPServer, _kind: &str) -> bool {
        false
    }
    fn create(
        &self,
        _request: &mut ClientRequest<'_>,
        _context: &mut McpContext,
    ) -> impl Future<Output = Result<Self, DiscoveryError>> + Send {
        ready(Ok(self.clone()))
    }
}
impl Connection for Replay {
    fn fingerprint(&self) -> Result<String, DiscoveryError> {
        Ok("fingerprint".to_owned())
    }
    fn list_prompts(self) -> impl Future<Output = Result<Vec<Prompt>, DiscoveryError>> + Send {
        let count = self.calls.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        if self.fail {
            return ready(Err(DiscoveryError::Session(SessionError::Cancelled)));
        }
        ready(
            serde_json::from_str(&format!(r#"[{{"name":"item{count}"}}]"#))
                .map_err(DiscoveryError::from),
        )
    }
    fn list_resources(self) -> impl Future<Output = Result<Vec<Resource>, DiscoveryError>> + Send {
        ready(Ok(Vec::new()))
    }
    fn list_templates(
        self,
    ) -> impl Future<Output = Result<Vec<ResourceTemplate>, DiscoveryError>> + Send {
        ready(Ok(Vec::new()))
    }
    fn get_prompt(
        &mut self,
        _request: GetPromptRequestParams,
    ) -> impl Future<Output = Result<GetPromptResult, DiscoveryError>> + Send {
        ready(Ok(GetPromptResult::default()))
    }
    fn read_resource(
        &mut self,
        _url: Url,
    ) -> impl Future<Output = Result<ReadResourceResult, DiscoveryError>> + Send {
        ready(Ok(ReadResourceResult::default()))
    }
}
