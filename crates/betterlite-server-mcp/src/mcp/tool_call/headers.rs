use crate::mcp::upstream_auth::openapi::openapi_forwarded_headers;
use crate::mcp::upstream_auth::{
    AuthError, Headers, RawHeaders, client_forwarded_auth_headers, has_header,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::client_auth_headers::lookup::{ServerAuthHeaders, lookup_server_auth};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;
pub struct HeaderInput<'call> {
    pub server: &'call MCPServer,
    pub credential: Option<&'call AuthValue>,
    pub oauth: Option<&'call Headers>,
    pub raw: &'call RawHeaders,
    pub auth: Option<&'call UserAPIKeyAuth>,
}
pub fn prepare_headers(
    input: &HeaderInput<'_>,
    static_headers: Option<&Headers>,
    hook: Option<&Headers>,
) -> Result<Headers, AuthError> {
    let server = input.server;
    let forwards = (server.fields.auth_type == Some(MCPAuth::Oauth2)
        && !server.has_client_credentials())
        || server.is_client_forwarded_token();
    let mut headers = if forwards {
        client_forwarded_auth_headers(server, input.oauth, input.raw, input.auth)?
            .unwrap_or_default()
    } else {
        Headers::new()
    };
    headers.extend(openapi_forwarded_headers(server, input.raw, input.auth)?.unwrap_or_default());
    if let Some(values) = static_headers {
        headers.extend(values.clone());
    }
    if let Some(injected) = hook {
        merge_hook(input, &mut headers, injected);
    }
    Ok(headers)
}
fn merge_hook(input: &HeaderInput<'_>, headers: &mut Headers, hook: &Headers) {
    let occupied = match input.credential {
        Some(AuthValue::Headers(values)) => has_header(values, "Authorization"),
        Some(AuthValue::Text(_)) => input.server.fields.auth_type != Some(MCPAuth::ApiKey),
        None => false,
    };
    let drop_auth =
        has_header(hook, "Authorization") && (has_header(headers, "Authorization") || occupied);
    if drop_auth {
        let name = input
            .server
            .fields
            .server_name
            .as_ref()
            .unwrap_or(&input.server.fields.name);
        tracing::warn!(
            "MCPServerManager: dropping hook-injected 'Authorization' header for server '{name}' because an upstream credential already occupies the Authorization slot; the existing credential is kept."
        );
    }
    headers.extend(
        hook.iter()
            .filter(|(name, _value)| !drop_auth || !name.eq_ignore_ascii_case("authorization"))
            .map(|(name, value)| (name.clone(), value.clone())),
    );
}
#[must_use]
pub fn select_credential(
    server: &MCPServer,
    per_server: Option<&ServerAuthHeaders>,
    fallback: Option<&SecretString>,
) -> Option<AuthValue> {
    let selected = per_server.and_then(|values| {
        lookup_server_auth(
            values,
            server.fields.alias.as_deref(),
            server.fields.server_name.as_deref(),
            server.fields.access_groups.as_deref().unwrap_or_default(),
        )
    });
    selected
        .cloned()
        .map(AuthValue::Headers)
        .or_else(|| fallback.cloned().map(AuthValue::Text))
}
