use super::{Ports, access, listing::ServerListing};
use crate::api::mcp_rest_tools::{
    error::{ToolFetchError, ToolFilterError},
    facts::CallerFacts,
    ports::{FaultTag, ListFault, OutcomeWire, ServerOutcome, ServerToolsRequest, ToolListPorts},
    types::VirtualToolDefinition,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth as Auth;
use betterlite_mcp::faults::list_outcomes::{self, ListFaultCategory as Category, ServerListFault};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::error::{RestAccessError as Error, RestDetail};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tool_access::checks::tool_is_granted;
use betterlite_server_mcp::mcp::{
    catalog_guard::{guard::CallerContext, types::MCPTool},
    ops_listing::merge,
    ops_scoping::tools::filter_tools,
    tool_listing::catalog::Logging,
    tool_search::virtual_tools::VIRTUAL_TOOL_DEFINITIONS,
    transport_checks::gates::{allowlist_from_settings, reject_disallowed_client},
};
impl ToolListPorts for Ports {
    async fn list_server_tools(
        &self,
        request: ServerToolsRequest<'_>,
    ) -> Result<Vec<MCPTool>, ToolFetchError> {
        // B4727 has already decoded these facts from the same acting key.
        let caller = request
            .user_auth
            .and_then(|key| CallerFacts::read(key).ok())
            .map(|facts| CallerContext {
                user_id: facts.user_id,
                team_id: facts.team_id,
                end_user_id: facts.end_user_id,
                api_key_hash: facts.api_key_hash,
            });
        let logging = Logging {
            alerts: &self.alerts,
            hook: self,
            sender: self,
            caller: caller.as_ref(),
            headers: request.raw_headers,
            identity_headers: &self.scan.identity_header_names,
            credential_headers: &self.scan.upstream_credential_names,
            custom_key_header: self.scan.custom_key_header_name.as_deref(),
            client_auth_header: &self.scan.client_side_auth_header_name,
        };
        Box::pin(ServerListing::from(request).list_server_tools(&self.upstream.listing, &logging))
            .await
    }
    fn filter_allowed_tools(&self, mut tools: Vec<MCPTool>, server: &MCPServer) -> Vec<MCPTool> {
        filter_tools(&mut tools, server, &self.mcp.core.registry.prefixes);
        tools
    }
    async fn filter_key_permissions(
        &self,
        mut tools: Vec<MCPTool>,
        server_id: &str,
        auth: &Auth,
    ) -> Result<Vec<MCPTool>, ToolFilterError> {
        let allowed = access::permissions(self, server_id, auth)
            .await
            .map_err(|error| ToolFilterError::Permission(error.to_string()))?;
        tools.retain(|tool| tool_is_granted(&tool.name, allowed.as_deref()));
        Ok(tools)
    }
    fn classify_list_failure(&self, error: &ToolFetchError) -> ListFault {
        match error {
            ToolFetchError::UpstreamAuth(value) => ListFault {
                tag: if value.status_code == 403 {
                    FaultTag::Forbidden
                } else {
                    FaultTag::AuthRequired
                },
                status_code: Some(value.status_code),
            },
            ToolFetchError::Listed(value) => value.fault.clone(),
        }
    }
    fn list_fault_http_status(&self, fault: &ListFault) -> u16 {
        let value = ServerListFault::from(fault);
        list_outcomes::list_fault_http_status(&value)
    }
    fn outcome_wire_value(&self, outcome: &ServerOutcome) -> OutcomeWire {
        let value = match outcome {
            ServerOutcome::Ok { tool_count } => {
                list_outcomes::ServerOutcome::Ok(list_outcomes::ServerListOk {
                    tool_count: *tool_count,
                })
            }
            ServerOutcome::Fault(fault) => {
                list_outcomes::ServerOutcome::Fault(ServerListFault::from(fault))
            }
        };
        let (status, tool_count, http_status) = match list_outcomes::outcome_wire_value(&value) {
            list_outcomes::OutcomeWireValue::Ok { status, tool_count } => {
                (status, Some(tool_count), None)
            }
            list_outcomes::OutcomeWireValue::Fault {
                status,
                http_status,
            } => (FaultTag::from(status).as_str(), None, http_status),
        };
        OutcomeWire {
            status,
            tool_count,
            http_status,
        }
    }
    fn aggregate_server_key(&self, server: &MCPServer) -> String {
        merge::aggregate_server_key(server, &self.mcp.core.registry.prefixes)
    }
    fn reject_client(&self, headers: &RawHeaders, auth: &Auth) -> Result<(), Error> {
        let allowlist = allowlist_from_settings(&self.state.shared.proxy_config.general_settings);
        let mut raw = HeaderMap::new();
        for (key, value) in headers.items() {
            let name = HeaderName::try_from(key).map_err(|error| Error::Port(error.to_string()))?;
            let entry =
                HeaderValue::try_from(value).map_err(|error| Error::Port(error.to_string()))?;
            raw.append(name, entry);
        }
        reject_disallowed_client(allowlist.as_ref(), &raw, Some(auth)).map_err(|error| {
            Error::Http {
                status: error.status,
                detail: RestDetail::Text(error.detail.to_string()),
            }
        })
    }
    fn virtual_tool_definitions(&self) -> Vec<VirtualToolDefinition> {
        VIRTUAL_TOOL_DEFINITIONS
            .iter()
            .filter_map(|tool| {
                let schema = serde_json::to_value(&tool.input_schema)
                    .and_then(serde_json::from_value)
                    .inspect_err(|error| tracing::error!(%error,"invalid MCP virtual tool schema"))
                    .ok()?;
                Some(VirtualToolDefinition {
                    name: tool.name.to_owned(),
                    description: tool.description.to_owned(),
                    input_schema: schema,
                })
            })
            .collect()
    }
}
impl From<&ListFault> for ServerListFault {
    fn from(fault: &ListFault) -> Self {
        let tag = match fault.tag {
            FaultTag::AuthRequired => Category::AuthRequired,
            FaultTag::Forbidden => Category::Forbidden,
            FaultTag::Timeout => Category::Timeout,
            FaultTag::Unreachable => Category::Unreachable,
            FaultTag::UpstreamError => Category::UpstreamError,
            FaultTag::Internal => Category::Internal,
        };
        Self {
            tag,
            status_code: fault.status_code,
        }
    }
}
