#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use tokio::time::sleep;
use uuid::Uuid;

use crate::api::api_boundaries::{ApiLimits, JsonBoundary};
use crate::api::responses_mcp_discovery::records::DiscoverySettings;
use crate::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use crate::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
};
use crate::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use crate::api::responses_mcp_selection::records::SelectionSettings;

use super::ChatMcpPlans;
use super::records::{ChatMcpPlansInput, ChatMcpPlansResult};

pub(super) struct Fixture(pub Vec<McpTool>, pub Duration);

impl McpServerRegistry for Fixture {
    fn registered_servers(&self) -> Vec<MCPServer> {
        Vec::new()
    }
}

#[async_trait]
impl ToolsetCatalog for Fixture {
    type Error = Infallible;
    fn has_database(&self) -> bool {
        false
    }
    async fn toolset_by_name_cached(&self, _name: &str) -> Result<Option<MCPToolset>, Self::Error> {
        Ok(None)
    }
}

#[async_trait]
impl ToolsetPermissionSource for Fixture {
    type Error = Infallible;
    async fn resolve_toolset_permissions(
        &self,
        _ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, Self::Error> {
        Ok(BTreeMap::new())
    }
}

#[async_trait]
impl McpToolListing for Fixture {
    type Auth = String;
    type Error = Infallible;
    fn has_database(&self) -> bool {
        false
    }
    async fn list_tools(
        &self,
        request: &ToolListingRequest<'_, String>,
    ) -> Result<Vec<McpTool>, Self::Error> {
        assert_eq!(request.list_tools_log_source, "responses");
        assert!(request.log_list_tools_to_spendlogs);
        assert_eq!(request.litellm_trace_id, Some("trace"));
        sleep(self.1).await;
        Ok(self.0.clone())
    }
    async fn allowed_servers(
        &self,
        _request: &AllowedServersRequest<'_, String>,
    ) -> Result<Vec<MCPServer>, Self::Error> {
        Ok(Vec::new())
    }
    async fn lookup_toolset(
        &self,
        _request: &ToolsetLookupRequest<'_, String>,
    ) -> Result<ToolsetLookup, Self::Error> {
        Ok(ToolsetLookup::Missing)
    }
}

pub(super) fn input(tools: &str) -> ChatMcpPlansInput<String> {
    serde_json::from_str(&format!(r#"{{"model":"test","messages":[{{"role":"user","content":"hello"}}],"tools":{tools},"request":{{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{{"tags":["tag"]}}}}}}"#)).unwrap()
}

pub(super) fn service(fetched: Vec<McpTool>) -> ChatMcpPlans<Fixture, Fixture, Fixture, Fixture> {
    ChatMcpPlans {
        discovery: ResponsesMcpDiscovery {
            listing: Fixture(fetched, Duration::ZERO),
            permissions: Fixture(Vec::new(), Duration::ZERO),
            registry: Fixture(Vec::new(), Duration::ZERO),
            settings: DiscoverySettings {
                header_name: "x-mcp-auth".to_owned(),
                tags: SelectionSettings::default(),
            },
            limits: ApiLimits::default(),
        },
        catalog: Fixture(Vec::new(), Duration::ZERO),
        timeout: Duration::from_secs(10),
    }
}

pub(super) async fn prepare(
    request: ChatMcpPlansInput<String>,
    fetched: Vec<McpTool>,
) -> ChatMcpPlansResult<String> {
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let result = service(fetched)
        .prepare(&request, &context, JsonBoundary { known_bytes: 4096 })
        .await
        .unwrap();
    assert_eq!(result.call_state, *context.view().state);
    result
}
