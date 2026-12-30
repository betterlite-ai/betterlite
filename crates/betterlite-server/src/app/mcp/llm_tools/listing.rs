use super::hooks::rejected;
use super::{McpLlmTools, Ports, execution::transport};
use crate::api::mcp_rest_tools::error::ToolListError;
use betterlite_auth::{
    resolved_key::auth::UserAPIKeyAuth as Auth,
    source_auth::with_explicit_grants_only,
    toolset_scope::{scope_to_toolset, toolset_view},
};
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::responses_mcp_dispatch::interception::input::tag_texts;
use betterlite_core::api::{
    request_destination::RequestData,
    responses_mcp_discovery::ToolListingRequest,
    responses_mcp_execute::error::ExecuteError,
    responses_mcp_selection::records::{McpPermissionContext, TOOLSET_SCOPE_ID},
};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_mcp::{
    allowed_union::UnionError,
    auth::object_permission_hydration::record::{AuthDecodeError, MCP_ALL_TOOLS_WILDCARD, McpAuth},
    registry::permissions::PermissionExpansion as _,
    rest_access::{allowed::AccessContexts as _, error::RestAccessError},
    tools::schemas::McpTool,
};
use betterlite_models::decisions::Json;
use betterlite_sdk::completion_call::error::CompletionCallError;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::HeaderSanitizeContext,
    ops_auth::HeaderInput,
    ops_listing::{
        Request,
        error::OperationsError,
        logging::{Disabled, RequestData as Listing, SpendLog},
    },
    ops_scoping::denial::Denial,
};
use secrecy::SecretString;
use std::collections::BTreeMap;

pub(super) fn raw(headers: Option<&BTreeMap<String, String>>) -> Vec<(String, SecretString)> {
    headers
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), SecretString::from(value.as_str())))
        .collect()
}
#[derive(Debug, thiserror::Error)]
pub(crate) enum ListingError {
    #[error(transparent)]
    Access(#[from] UnionError),
    #[error(transparent)]
    Read(#[from] RestAccessError),
    #[error(transparent)]
    Decode(#[from] AuthDecodeError),
    #[error("MCP caller facts unavailable")]
    Caller(#[from] ToolListError),
    #[error("MCP listing failed")]
    Operations(#[from] OperationsError<RestAccessError>),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub(super) async fn effective(
    ports: &Ports,
    key: Option<&Auth>,
    permissions: Option<&McpPermissionContext>,
) -> Result<Option<Auth>, ListingError> {
    let Some(row) = permissions
        .filter(|scope| scope.explicit_grants_only)
        .and_then(|scope| scope.object_permission.as_ref())
    else {
        return Ok(key.cloned());
    };
    let Some(auth) = key else { return Ok(None) };
    if toolset_view(auth).opts_out_of_mcp.0 {
        return Ok(key.cloned());
    }
    // A directly named server still requires access independent of the selected toolset.
    let allowed = ports.allowed_servers(auth).await?;
    let own = McpAuth::from_auth(auth)?
        .object_permission
        .and_then(|permission| permission.mcp_tool_permissions);
    let registry = ports.mcp.core.registry.servers.read().await;
    let mut grants = registry.expand_tool_permissions(own.as_ref());
    let selected =
        registry.expand_permission_list(row.mcp_servers.0.as_deref().unwrap_or_default());
    for (id, tools) in registry.expand_tool_permissions(row.mcp_tool_permissions.as_ref()) {
        grants.entry(id).or_default().extend(tools);
    }
    for id in selected.into_iter().filter(|id| allowed.contains(id)) {
        grants
            .entry(id)
            .or_insert_with(|| vec![MCP_ALL_TOOLS_WILDCARD.to_owned()]);
    }
    let scoped = scope_to_toolset(auth, TOOLSET_SCOPE_ID, &grants);
    Ok(Some(with_explicit_grants_only(scoped)))
}

pub(super) fn request<'call>(
    services: &'call Ports,
    auth: Option<&'call Auth>,
    names: Option<&'call [String]>,
) -> Request<'call> {
    Request {
        headers: HeaderInput {
            per_server: None,
            fallback: None,
            oauth: None,
            raw: &[],
            auth,
            scope: None,
        },
        names,
        client_ip: None,
        root_path: &services.upstream.clients.settings.scalar_root_path,
        proxy_mode: false,
    }
}

pub(super) async fn list<A>(
    adapter: &McpLlmTools<A>,
    input: &ToolListingRequest<'_, A>,
) -> Result<Vec<McpTool>, ListingError>
where
    A: Sync,
{
    let services = adapter.services()?;
    let key = effective(&services, adapter.key.as_deref(), input.permissions).await?;
    let mut request = request(&services, key.as_ref(), input.servers);
    request.headers.per_server = input.mcp_server_auth_headers;
    request.headers.fallback = input.mcp_auth_header;
    let headers = raw(input.raw_headers);
    request.headers.raw = &headers;
    let result = if input.log_list_tools_to_spendlogs {
        let tags = tag_texts(input.request_tags);
        let log = SpendLog {
            sink: &services,
            source: Some(input.list_tools_log_source),
            trace_id: input.litellm_trace_id,
            tags: Some(&tags),
            header_policy: HeaderSanitizeContext::from(&adapter.scan),
        };
        Box::pin(services.model_tools(&request, log)).await
    } else {
        Box::pin(services.model_tools(&request, Disabled)).await
    }?;
    Ok(serde_json::from_value(serde_json::to_value(result)?)?)
}

impl From<ListingError> for CompletionCallError {
    fn from(error: ListingError) -> Self {
        let ListingError::Operations(OperationsError::Scope(Denial::Forbidden { detail })) = error
        else {
            return Self::McpLoop(Box::new(ChatMcpError::Execute(transport(error))));
        };
        Self::Dispatch(DispatchError::Rejected {
            status: 403,
            error_type: "permission_error".to_owned(),
            param: None,
            code: "403".to_owned(),
            message: detail.error,
        })
    }
}

pub(super) fn spend_data(data: &Listing<'_>) -> Result<RequestData, ExecuteError> {
    let encode = |source| ExecuteError::Metadata { source };
    let mut fields = data.principal_metadata.clone();
    let metadata = fields
        .entry("metadata".to_owned())
        .or_insert_with(|| Json::Object(RequestData::new()));
    if let Json::Object(values) = metadata {
        let mut spend = wire_fields! { RequestData, Json;
            "mcp_operation":data.operation,"source":data.source
        }
        .map_err(encode)?;
        if let Some(servers) = data.requested_servers {
            let names = convert(&servers).map_err(rejected)?;
            spend.insert("requested_mcp_servers".to_owned(), names);
        }
        let listing = wire_fields! { RequestData, Json;
            "headers":data.headers,"tags":data.tags,"spend_logs_metadata":spend
        }
        .map_err(encode)?;
        values.extend(listing);
    }
    let content = wire_fields! { RequestData, Json;
        "operation":data.input.operation,"requested_servers":data.input.requested_servers
    }
    .map_err(encode)?;
    let input = wire_fields! { RequestData, Json; "role":data.input.role,"content":content }
        .map_err(encode)?;
    fields.extend(wire_fields! { RequestData, Json;
        "model":data.model,"call_type":data.call_type,"litellm_call_id":data.call_id.to_string(),
        "litellm_trace_id":data.trace_id,"user":data.user,"input":[input]
    }
    .map_err(encode)?);
    Ok(fields)
}
