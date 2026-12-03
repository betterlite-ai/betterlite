use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, get_server_prefix};

use crate::mcp::catalog_guard::guard::GuardrailHook;

use super::ToolListState;
use super::error::{ToolFetchError, ToolListError};
use super::facts::{CallerFacts, RequestFacts};
use super::fetch::{ToolFetchContext, fetch_server_tools};
use super::ports::{ToolListDeps, ToolListPorts};
use super::reply::ToolListReply;
use super::types::{ToolResponseObject, ToolsBody};

pub struct SingleRequest<'request> {
    pub facts: &'request RequestFacts,
    pub auth: &'request UserAPIKeyAuth,
    pub caller: &'request CallerFacts,
    pub requested: &'request str,
    pub allowed: &'request [String],
}

pub async fn list_single<P, H>(
    state: &ToolListState<P, H>,
    request: SingleRequest<'_>,
    apply_filters: bool,
) -> Result<ToolListReply, ToolListError>
where
    P: ToolListDeps,
    H: GuardrailHook + Sync,
{
    let resolved = {
        let registry = state.registry.read().await;
        resolve_target(
            &registry,
            request.requested,
            request.allowed,
            request.facts.client_ip.as_deref(),
        )
    };
    let Some(server) = resolved? else {
        return Ok(server_not_found(request.requested));
    };
    let context = ToolFetchContext {
        facts: request.facts,
        auth: request.auth,
        caller: request.caller,
        apply_filters,
        guardrails: true,
        prefetched: None,
    };
    match fetch_server_tools(state.ports.as_ref(), &context, &server).await {
        Ok(tools) => Ok(success(tools)),
        Err(error) => single_error(state.ports.as_ref(), &server, &state.server_prefix, error),
    }
}

// _list_tools_for_single_server: a name or alias resolves to an allowed id, then the IP check, then access
fn resolve_target(
    registry: &ServerRegistry,
    requested: &str,
    allowed: &[String],
    client_ip: Option<&str>,
) -> Result<Option<MCPServer>, RestAccessError> {
    let mut canonical = requested.to_owned();
    if !allowed.iter().any(|id| id == requested) {
        let name_resolved = registry.server_by_name(requested, None).cloned();
        let allowed_by_name = name_resolved
            .as_ref()
            .filter(|server| allowed.iter().any(|id| id == &server.fields.server_id));
        match allowed_by_name {
            Some(server) => canonical = server.fields.server_id.clone(),
            None => {
                return Err(refusal(
                    registry,
                    requested,
                    name_resolved.as_ref(),
                    client_ip,
                ));
            }
        }
    }
    Ok(registry.server_by_id(&canonical, None).cloned())
}

fn refusal(
    registry: &ServerRegistry,
    requested: &str,
    name_resolved: Option<&MCPServer>,
    client_ip: Option<&str>,
) -> RestAccessError {
    let server = registry.server_by_id(requested, None).or(name_resolved);
    if let (Some(record), Some(ip)) = (server, client_ip)
        && !registry.is_accessible_from_ip(record, Some(ip))
    {
        return RestAccessError::Http {
            status: 403,
            detail: RestDetail::ErrorMessage {
                error: "ip_filtering".to_owned(),
                message: format!(
                    "MCP server '{requested}' is not accessible from your IP address ({ip}). This server is restricted to internal networks only. To make it externally accessible, set 'available_on_public_internet: true' in the server configuration."
                ),
            },
        };
    }
    RestAccessError::Http {
        status: 403,
        detail: RestDetail::ErrorMessage {
            error: "access_denied".to_owned(),
            message: format!("The key is not allowed to access server {requested}"),
        },
    }
}

fn single_error<P>(
    ports: &P,
    server: &MCPServer,
    prefix_policy: &PrefixPolicy,
    error: ToolListError,
) -> Result<ToolListReply, ToolListError>
where
    P: ToolListPorts,
{
    match &error {
        ToolListError::Fetch(ToolFetchError::UpstreamAuth(_)) => {}
        ToolListError::Fetch(fetch_error @ ToolFetchError::Listed(_)) => {
            let fault = ports.classify_list_failure(fetch_error);
            let status = ports.list_fault_http_status(&fault);
            return Err(ToolListError::Access(RestAccessError::Http {
                status,
                detail: RestDetail::ErrorMessage {
                    error: fault.tag.as_str().to_owned(),
                    message: format!(
                        "Failed to list tools from server {}",
                        get_server_prefix(server, prefix_policy)
                    ),
                },
            }));
        }
        ToolListError::Access(_) | ToolListError::Internal(_) => {
            return Ok(server_error(server, &error));
        }
    }
    Err(error)
}

fn server_not_found(requested: &str) -> ToolListReply {
    ToolListReply::json(
        200,
        &ToolsBody::<ToolResponseObject> {
            tools: Vec::new(),
            error: Some("server_not_found".to_owned()),
            message: format!("Server with id {requested} not found"),
        },
    )
}

fn success(tools: Vec<ToolResponseObject>) -> ToolListReply {
    ToolListReply::json(
        200,
        &ToolsBody {
            tools,
            error: None,
            message: "Successfully retrieved tools".to_owned(),
        },
    )
}

fn server_error(server: &MCPServer, error: &ToolListError) -> ToolListReply {
    ToolListReply::json(
        200,
        &ToolsBody::<ToolResponseObject> {
            tools: Vec::new(),
            error: Some("server_error".to_owned()),
            message: format!(
                "Failed to get tools from server {}: {}",
                server.fields.name,
                error.detail_message()
            ),
        },
    )
}
