use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use url::Url;

use super::GatewayOperations;
use crate::mcp::ops_auth::prepare_headers;
use crate::mcp::ops_gateway::backend::{
    DetailCall, GatewayBackend, ListingCall, ScopedCall, context_headers,
};
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::{GatewayError, METHOD_NOT_FOUND, PROXY_UNAVAILABLE};
use crate::mcp::ops_gateway::results::{
    GatewayResult, ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult,
};
use crate::mcp::ops_listing::backend::{DiscoveryItems, DiscoveryKind};

const PROMPT_NOT_ALLOWED: &str = "User not allowed to get this prompt.";
const RESOURCE_NOT_ALLOWED: &str = "User not allowed to read this resource.";
const MULTIPLE_SERVERS: &str =
    "Multiple MCP servers configured; read_resource currently supports exactly one allowed server.";

// Which listing an operation answers: LiteLLM writes the same body once per MCP result type
#[derive(Clone, Copy)]
pub(super) enum ListingKind {
    Prompts,
    Resources,
    Templates,
}

impl<Backend: GatewayBackend> GatewayOperations<Backend> {
    // _execute_list_prompts, _execute_list_resources and _execute_list_resource_templates
    pub(super) async fn listing(
        &self,
        kind: ListingKind,
        context: &OperationContext,
    ) -> Result<GatewayResult, GatewayError> {
        if context.mcp_proxy_mode {
            return Err(proxy_rejection());
        }
        let discovery = match kind {
            ListingKind::Prompts => DiscoveryKind::Prompts,
            ListingKind::Resources => DiscoveryKind::Resources,
            ListingKind::Templates => DiscoveryKind::Templates,
        };
        let items = self.discover(discovery, context).await;
        Ok(match kind {
            ListingKind::Prompts => GatewayResult::ListPrompts(ListPromptsResult {
                prompts: items.prompts,
                next_cursor: None,
                meta: None,
            }),
            ListingKind::Resources => GatewayResult::ListResources(ListResourcesResult {
                resources: items.resources,
                next_cursor: None,
                meta: None,
            }),
            ListingKind::Templates => {
                GatewayResult::ListResourceTemplates(ListResourceTemplatesResult {
                    resource_templates: items.templates,
                    next_cursor: None,
                    meta: None,
                })
            }
        })
    }

    // _execute_get_prompt: address one server by its name, then read the bare prompt from it
    pub(super) async fn get_prompt_operation(
        &self,
        params: GetPromptRequestParams,
        context: &OperationContext,
    ) -> Result<GatewayResult, GatewayError> {
        if context.mcp_proxy_mode {
            return Err(proxy_rejection());
        }
        let allowed = self
            .backend
            .request_scope(ScopedCall::from_context(context))
            .await?;
        if allowed.is_empty() {
            return Err(GatewayError::Http {
                status: 403,
                detail: JsonValue::String(PROMPT_NOT_ALLOWED.to_owned()),
            });
        }
        let (bare_name, server_name) = split_server_prefix(&params.name, &self.prefixes.separator);
        let Some(server) = allowed
            .iter()
            .find(|candidate| candidate.fields.name == server_name)
        else {
            return Err(GatewayError::Http {
                status: 403,
                detail: JsonValue::String(PROMPT_NOT_ALLOWED.to_owned()),
            });
        };
        let call = detail_call(server, context)?;
        let prompt = GetPromptRequestParams {
            name: bare_name.to_owned(),
            arguments: params.arguments,
        };
        let result = self.backend.get_prompt(call, prompt).await?;
        Ok(GatewayResult::GetPrompt(result))
    }

    // _execute_read_resource: exactly one allowed server, addressed by the request's URI
    pub(super) async fn read_resource_operation(
        &self,
        url: Url,
        context: &OperationContext,
    ) -> Result<GatewayResult, GatewayError> {
        if context.mcp_proxy_mode {
            return Err(proxy_rejection());
        }
        let allowed = self
            .backend
            .request_scope(ScopedCall::from_context(context))
            .await?;
        let mut servers = allowed.into_iter();
        let Some(server) = servers.next() else {
            return Err(GatewayError::Http {
                status: 403,
                detail: JsonValue::String(RESOURCE_NOT_ALLOWED.to_owned()),
            });
        };
        if servers.next().is_some() {
            return Err(GatewayError::Http {
                status: 400,
                detail: JsonValue::String(MULTIPLE_SERVERS.to_owned()),
            });
        }
        let call = detail_call(&server, context)?;
        let result = self.backend.read_resource(call, url).await?;
        Ok(GatewayResult::ReadResource(result))
    }

    pub(super) async fn discover(
        &self,
        kind: DiscoveryKind,
        context: &OperationContext,
    ) -> DiscoveryItems {
        self.backend
            .discover(kind, ListingCall::from_context(context))
            .await
    }
}

// _reject_mcp_proxy_operation, written where each prompt and resource operation rejects
fn proxy_rejection() -> GatewayError {
    GatewayError::Mcp {
        code: METHOD_NOT_FOUND,
        message: PROXY_UNAVAILABLE.to_owned(),
    }
}

// _prepare_mcp_server_headers with no fan-out scope, as mcp_get_prompt and mcp_read_resource call it
fn detail_call<'call>(
    server: &'call MCPServer,
    context: &'call OperationContext,
) -> Result<DetailCall<'call>, GatewayError> {
    let headers = prepare_headers(
        server,
        &context_headers(context),
        &mut McpContext::default(),
    )
    .map_err(|error| GatewayError::Other {
        error_type: "AuthError".to_owned(),
        message: error.to_string(),
    })?;
    Ok(DetailCall {
        server,
        headers,
        auth: context.user_api_key_auth.as_ref(),
        raw_headers: context.raw_headers.as_slice(),
        client_ip: context.client_ip.as_deref(),
    })
}

// split_server_prefix_from_name: the first separator splits, and no separator means no server
fn split_server_prefix<'name>(name: &'name str, separator: &str) -> (&'name str, &'name str) {
    match name.split_once(separator) {
        Some((server, bare)) => (bare, server),
        None => (name, ""),
    }
}
