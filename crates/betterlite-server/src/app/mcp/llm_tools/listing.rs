use super::{McpLlmTools, Ports};
use betterlite_auth::{
    resolved_key::auth::UserAPIKeyAuth as Auth, source_auth::with_explicit_grants_only,
    toolset_scope::scope_to_toolset,
};
use betterlite_core::api::{
    responses_mcp_discovery::ToolListingRequest,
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
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::HeaderSanitizeContext,
    ops_auth::HeaderInput,
    ops_listing::{
        Request,
        error::OperationsError,
        logging::{Disabled, SpendLog},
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
    #[error(transparent)]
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
    grants.retain(|id, _| selected.contains(id) && allowed.contains(id));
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
        let tags: Vec<_> = input
            .request_tags
            .iter()
            .filter_map(|tag| {
                let Json::Text(text) = tag else { return None };
                Some(text.clone())
            })
            .collect();
        let log = SpendLog {
            sink: &services,
            source: Some(input.list_tools_log_source),
            trace_id: input.litellm_trace_id,
            tags: Some(&tags),
            header_policy: HeaderSanitizeContext {
                upstream_credential_names: &adapter.credential_names(),
                identity_header_names: &adapter.identity_headers,
                custom_key_header_name: adapter.key_header.as_deref(),
                client_side_auth_header_name: &adapter.settings.header_name,
            },
        };
        Box::pin(services.model_tools(&request, log)).await
    } else {
        Box::pin(services.model_tools(&request, Disabled)).await
    }
    .inspect_err(|error| {
        if let OperationsError::Scope(Denial::Forbidden { detail }) = error {
            let _first = adapter.denied.set(detail.clone());
        }
    })?;
    Ok(serde_json::from_value(serde_json::to_value(result)?)?)
}

impl From<ListingError> for CompletionCallError {
    fn from(error: ListingError) -> Self {
        match error {
            ListingError::Operations(OperationsError::Scope(Denial::Forbidden { detail })) => {
                Self::Dispatch(DispatchError::Rejected {
                    status: 403,
                    error_type: "permission_error".to_owned(),
                    param: None,
                    code: "403".to_owned(),
                    message: detail.error,
                })
            }
            other => Self::Conversion {
                message: other.to_string(),
            },
        }
    }
}
