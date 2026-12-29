use super::{McpLlmTools, Ports, ports::failed};
use crate::app::mcp::identity::access::registry::union;
use betterlite_auth::{
    resolved_key::auth::UserAPIKeyAuth as Auth, source_auth::with_explicit_grants_only,
};
use betterlite_core::api::{
    responses_mcp_discovery::ToolListingRequest,
    responses_mcp_selection::records::McpPermissionContext,
};
use betterlite_mcp::{
    access::{AccessScope, ServerAccess},
    allowed_union::UnionError,
    registry::permissions::PermissionExpansion as _,
    server_record::MCPServer,
    tools::schemas::McpTool,
};
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::{
    catalog_guard::{headers::HeaderSanitizeContext, types::MCPTool},
    ops_auth::HeaderInput,
    ops_listing::{
        Request,
        error::OperationsError,
        logging::{Disabled, SpendLog},
        scope::Scope,
    },
    ops_scoping::{
        denial::Denial,
        resolution::{ScopeError, reachable_servers},
    },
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
pub(super) struct Access<'a>(
    pub(super) &'a Ports,
    pub(super) Option<&'a McpPermissionContext>,
);
impl Scope for Access<'_> {
    type Error = UnionError;
    async fn servers(&self, r: &Request<'_>) -> Result<Vec<MCPServer>, Denial> {
        let Some(ids) = self
            .1
            .filter(|scope| scope.explicit_grants_only)
            .and_then(|scope| scope.object_permission.as_ref())
            .and_then(|row| row.mcp_servers.0.as_ref())
        else {
            return self.0.servers(r).await;
        };
        let key = r.headers.auth;
        let callers = self
            .0
            .mcp
            .identity
            .callers
            .as_ref()
            .map_err(failed)
            .map_err(ScopeError::from)?;
        let data = callers.sources.snapshot().await.map_err(ScopeError::from)?;
        let models = data.models();
        let view = data.view(&models);
        let source = union(&view);
        let expanded = source.registry.expand_permission_list(ids);
        let mut granted = Box::pin(source.allowed_servers(key, None))
            .await
            .map_err(ScopeError::from)?;
        granted.retain(|id| expanded.contains(id));
        let access = ServerAccess {
            server_ids: granted,
            scope: AccessScope::Scoped,
        };
        let scoped = key.cloned().map(with_explicit_grants_only);
        let allowed = Box::pin(source.allowed_servers(scoped.as_ref(), Some(access)))
            .await
            .map_err(ScopeError::from)?;
        Ok(reachable_servers(source.registry, &allowed, None))
    }
    async fn tools(
        &self,
        server: &MCPServer,
        auth: Option<&Auth>,
    ) -> Result<Option<Vec<String>>, UnionError> {
        let id = &server.fields.server_id;
        let effective = auth.cloned().map(|key| {
            if self.1.is_some_and(|scope| scope.explicit_grants_only) {
                with_explicit_grants_only(key)
            } else {
                key
            }
        });
        let allowed = self
            .0
            .tools(server, effective.as_ref())
            .await
            .map_err(failed)?;
        let grants = self
            .1
            .and_then(|scope| scope.object_permission.as_ref())
            .and_then(|row| row.mcp_tool_permissions.as_ref());
        let Some(names) = grants.and_then(|tools| tools.get(id)) else {
            return Ok(allowed);
        };
        let Some(mut tools) = allowed else {
            return Ok(Some(names.clone()));
        };
        tools.retain(|name| names.contains(name));
        Ok(Some(tools))
    }
}

pub(super) async fn list<A: Sync>(
    adapter: &McpLlmTools<A>,
    input: &ToolListingRequest<'_, A>,
) -> Result<Vec<McpTool>, UnionError> {
    let services = adapter.services()?;
    let request = Request {
        headers: HeaderInput {
            per_server: input.mcp_server_auth_headers,
            fallback: input.mcp_auth_header,
            oauth: None,
            raw: &raw(input.raw_headers),
            auth: adapter.key.as_deref(),
            scope: None,
        },
        names: input.servers,
        client_ip: None,
        root_path: &services.upstream.clients.settings.scalar_root_path,
        proxy_mode: false,
    };
    let result = discover(adapter, input, &services, &request).await;
    let tools = result.map_err(|error| {
        if let OperationsError::Scope(Denial::Forbidden { detail }) = &error {
            let _first = adapter.denied.set(detail.clone());
        }
        failed(error)
    })?;
    serde_json::to_value(tools)
        .and_then(serde_json::from_value)
        .map_err(failed)
}

async fn discover<A: Sync>(
    adapter: &McpLlmTools<A>,
    input: &ToolListingRequest<'_, A>,
    services: &Ports,
    request: &Request<'_>,
) -> Result<Vec<MCPTool>, OperationsError<UnionError>> {
    let scope = Access(services, input.permissions);
    if input.log_list_tools_to_spendlogs {
        let tags: Vec<_> = input
            .request_tags
            .iter()
            .filter_map(|tag| {
                if let Json::Text(text) = tag {
                    Some(text.clone())
                } else {
                    None
                }
            })
            .collect();
        let log = SpendLog {
            sink: services,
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
        Box::pin(services.model_tools(request, scope, log)).await
    } else {
        Box::pin(services.model_tools(request, scope, Disabled)).await
    }
}
