use std::collections::BTreeMap;
use std::error::Error as StdError;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::oauth_resource::challenge::byok_www_authenticate;
use betterlite_mcp::server_record::MCPServer;
use secrecy::ExposeSecret as _;

use crate::mcp::ops_auth::HeaderInput;
use crate::mcp::ops_auth::byok::{ByokChecks, ByokError, ChallengeDetail, CredentialRead};
use crate::mcp::ops_execution::error::{ExecutionError, USER_NOT_ALLOWED};
use crate::mcp::ops_execution::route::{Routed, Routing, resolve, tool_allowed};
use crate::mcp::ops_execution::types::Call;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::upstream_auth::RawHeaders;
use crate::mcp::upstream_client::resolution::identity;

// LiteLLM's routing plus server-level permission check, before the display-name and owner lookups run
pub(super) fn resolve_for_call<R>(routing: &R, call: &Call<'_>) -> Result<Routed, McpHttpError>
where
    R: Routing,
{
    let routed = resolve(
        routing,
        call.name,
        call.allowed_servers,
        call.requested_server_id,
    )?;
    if !routed.server_name.is_empty() && !tool_allowed(call.allowed_servers, &routed.server_name) {
        return Err(McpHttpError {
            status: 403,
            detail: JsonValue::String(USER_NOT_ALLOWED.to_owned()),
            headers: Vec::new(),
        });
    }
    Ok(routed)
}

pub(super) const fn header_input<'call>(call: &'call Call<'_>) -> HeaderInput<'call> {
    HeaderInput {
        per_server: call.server_auth_headers,
        fallback: call.mcp_auth_header.as_ref(),
        oauth: call.oauth2_headers,
        raw: call.raw_headers,
        auth: call.auth,
        scope: Some(call.allowed_servers),
        diagnostics: call.diagnostics,
    }
}

pub(super) fn raw_header_map(raw: &RawHeaders) -> BTreeMap<String, String> {
    raw.iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}

pub(super) fn server_name<'call>(server: &'call MCPServer, routed_name: &'call str) -> &'call str {
    if routed_name.is_empty() {
        &server.fields.name
    } else {
        routed_name
    }
}

pub(super) fn user_id<Access>(
    auth: Option<&UserAPIKeyAuth>,
) -> Result<Option<String>, ExecutionError<Access>>
where
    Access: StdError + Send + Sync + 'static,
{
    auth.map_or_else(
        || Ok(None),
        |value| {
            identity(Some(value))
                .map(|identity| identity.user)
                .map_err(|error| ExecutionError::internal("JSONDecodeError", error.to_string()))
        },
    )
}

pub(super) fn byok_challenge<Store, Access>(
    checks: &ByokChecks<'_, Store>,
    server: &MCPServer,
) -> ExecutionError<Access>
where
    Store: CredentialRead,
    Access: StdError + Send + Sync + 'static,
{
    let error = ByokError::Challenge {
        status: 401,
        detail: ChallengeDetail {
            error: "byok_auth_required",
            server_id: server.fields.server_id.clone(),
            server_name: server
                .fields
                .server_name
                .clone()
                .unwrap_or_else(|| server.fields.name.clone()),
            message: "No stored credential found for this BYOK server. Complete the OAuth authorization flow to provide your API key.",
        },
        www_authenticate: Some(byok_www_authenticate(
            checks.proxy_base_url,
            checks.root_path,
        )),
    };
    ExecutionError::from_byok(&error)
}
