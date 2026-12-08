use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::wire_compat::capabilities::policy::{GatewayVersionPolicy, VersionRequest};
use betterlite_mcp::wire_compat::tool_outcome::wire_compat_for;
use rmcp::RoleServer;
use rmcp::model::{ErrorData, ProtocolVersion};
use rmcp::service::RequestContext;

use super::results::error_code;
use crate::mcp::debug::auth_diagnostics::SharedAuthDiagnostics;
use crate::mcp::ops_gateway::context::{OperationContext, PrepareInput, prepare_context};
use crate::mcp::ops_gateway::error::{METHOD_NOT_FOUND, PROXY_UNAVAILABLE};
use crate::mcp::session_auth::SessionAuth;

// mcp_types.DEFAULT_NEGOTIATED_VERSION, what the SDK assumes when a peer never negotiated
const DEFAULT_SESSION_VERSION: &str = "2025-03-26";

// GatewayVersionPolicy's session check: the revision this request speaks, refused when unconfigured
pub(super) fn session_version(
    policy: &GatewayVersionPolicy,
    context: &RequestContext<RoleServer>,
) -> Result<String, ErrorData> {
    let requested = context.protocol_version();
    let protocol_version = requested
        .as_ref()
        .map_or(DEFAULT_SESSION_VERSION, ProtocolVersion::as_str);
    policy
        .negotiate(VersionRequest::Session {
            protocol_version: Some(protocol_version),
        })
        .map(str::to_owned)
        .map_err(super::super::version_error)
}

// _legacy_operation_context after the contextvars: snapshot the session auth and prepare the operation context
pub(super) fn operation_context(
    auth: &SessionAuth,
    mcp_context: &McpContext,
    protocol_version: &str,
) -> OperationContext {
    let user = auth.snapshot();
    let mut context = prepare_context(PrepareInput {
        user_api_key_auth: user.user_api_key_auth,
        mcp_auth_header: user.mcp_auth_header,
        mcp_servers: user.mcp_servers,
        mcp_server_auth_headers: Some(user.mcp_server_auth_headers),
        oauth2_headers: user.oauth2_headers,
        raw_headers: user.raw_headers,
        client_ip: user.client_ip,
        mcp_proxy_mode: mcp_context.proxy_mode,
        wire_compat: wire_compat_for(protocol_version),
        protocol_version: Some(protocol_version.to_owned()),
    });
    // the transport's shared handle, so a resolution this request records reaches the debug response headers
    context.diagnostics = mcp_context
        .request_scope
        .get::<SharedAuthDiagnostics>()
        .cloned();
    context
}

// _reject_mcp_proxy_operation: the prompt and resource handlers refuse before anything else runs
pub(super) fn ensure_not_proxy(proxy_mode: bool) -> Result<(), ErrorData> {
    if !proxy_mode {
        return Ok(());
    }
    Err(ErrorData::new(
        error_code(METHOD_NOT_FOUND),
        PROXY_UNAVAILABLE,
        None,
    ))
}
