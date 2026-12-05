use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, Prompt, ReadResourceResult, Resource, ResourceTemplate,
};
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server::mcp::upstream_client::ClientRequest;
use betterlite_server::mcp::upstream_discovery::{
    DiscoveryError,
    client::{ClientFactory, Connection},
};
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
    async fn create(
        &self,
        _request: &mut ClientRequest<'_>,
        _context: &mut McpContext,
    ) -> Result<Self, DiscoveryError> {
        Ok(self.clone())
    }
}
impl Connection for Replay {
    fn fingerprint(&self) -> Result<String, DiscoveryError> {
        Ok("fingerprint".to_owned())
    }
    async fn list_prompts(&mut self) -> Result<Vec<Prompt>, DiscoveryError> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        if self.fail {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        Ok(serde_json::from_str(&format!(
            r#"[{{"name":"item{count}"}}]"#
        ))?)
    }
    async fn list_resources(&mut self) -> Result<Vec<Resource>, DiscoveryError> {
        Ok(Vec::new())
    }
    async fn list_templates(&mut self) -> Result<Vec<ResourceTemplate>, DiscoveryError> {
        Ok(Vec::new())
    }
    async fn get_prompt(
        &mut self,
        _request: GetPromptRequestParams,
    ) -> Result<GetPromptResult, DiscoveryError> {
        Ok(GetPromptResult::default())
    }
    async fn read_resource(&mut self, _url: Url) -> Result<ReadResourceResult, DiscoveryError> {
        Ok(ReadResourceResult::default())
    }
}
