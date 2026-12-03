use std::collections::BTreeMap;
use std::future::Future;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::acting::ActingPorts;
use betterlite_mcp::rest_access::allowed::AccessContexts;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::rest_access::headers::ServerAuthHeader;
use betterlite_mcp::rest_access::user_tokens::UserTokenReads;
use betterlite_mcp::server_record::MCPServer;
use serde::Serialize;

use crate::mcp::catalog_guard::types::MCPTool;

use super::error::ToolFetchError;
use super::types::VirtualToolDefinition;

// The named arguments of _list_server_tools; the manager fetch itself is owned behind this port.
pub struct ServerToolsRequest<'request> {
    pub server: &'request MCPServer,
    pub server_auth_header: Option<ServerAuthHeader>,
    pub extra_headers: Option<BTreeMap<String, String>>,
    pub raw_headers: &'request BTreeMap<String, String>,
    pub client_ip: Option<&'request str>,
    pub user_auth: Option<&'request UserAPIKeyAuth>,
    pub guardrails: bool,
}

// ServerListFault.tag
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultTag {
    AuthRequired,
    Forbidden,
    Timeout,
    Unreachable,
    UpstreamError,
    Internal,
}

impl FaultTag {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthRequired => "auth_required",
            Self::Forbidden => "forbidden",
            Self::Timeout => "timeout",
            Self::Unreachable => "unreachable",
            Self::UpstreamError => "upstream_error",
            Self::Internal => "internal",
        }
    }
}

// ServerListFault
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListFault {
    pub tag: FaultTag,
    pub status_code: Option<u16>,
}

// ServerListOk | ServerListFault
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServerOutcome {
    Ok { tool_count: usize },
    Fault(ListFault),
}

impl ServerOutcome {
    #[must_use]
    pub const fn fault_tag(&self) -> Option<&'static str> {
        match self {
            Self::Ok { .. } => None,
            Self::Fault(fault) => Some(fault.tag.as_str()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OkStatus {
    Ok,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OkOutcome {
    pub status: OkStatus,
    pub tool_count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FaultOutcome {
    pub status: FaultTag,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

// outcome_wire_value: {"status": "ok", "tool_count": n} or {"status": tag, "http_status": status?}
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum OutcomeWire {
    Ok(OkOutcome),
    Fault(FaultOutcome),
}

pub trait ToolListPorts: Send + Sync {
    fn list_server_tools(
        &self,
        request: ServerToolsRequest<'_>,
    ) -> impl Future<Output = Result<Vec<MCPTool>, ToolFetchError>> + Send;

    fn filter_allowed_tools(&self, tools: Vec<MCPTool>, server: &MCPServer) -> Vec<MCPTool>;

    fn filter_key_permissions(
        &self,
        tools: Vec<MCPTool>,
        server_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<MCPTool>, String>> + Send;

    fn classify_list_failure(&self, error: &ToolFetchError) -> ListFault;

    fn list_fault_http_status(&self, fault: &ListFault) -> u16;

    fn outcome_wire_value(&self, outcome: &ServerOutcome) -> OutcomeWire;

    fn aggregate_server_key(&self, server: &MCPServer) -> String;

    fn reject_client(
        &self,
        headers: &RawHeaders,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RestAccessError>;

    fn virtual_tool_definitions(&self) -> Vec<VirtualToolDefinition>;
}

pub trait ToolListDeps: ToolListPorts + ActingPorts + AccessContexts + UserTokenReads {}

impl<T> ToolListDeps for T where T: ToolListPorts + ActingPorts + AccessContexts + UserTokenReads {}
