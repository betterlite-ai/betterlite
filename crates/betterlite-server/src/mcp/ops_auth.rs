pub mod byok;
pub mod initialize;
pub mod oauth;
pub mod subject;
mod tests;

use crate::mcp::debug::auth_diagnostics::{SharedAuthDiagnostics, record_auth_resolution};
use crate::mcp::upstream_auth::{
    AuthError, Headers, RawHeaders, caller_auth_fans_out, client_forwarded_auth_headers,
    should_strip_caller_auth, without_header,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::client_auth_headers::lookup::{ServerAuthHeaders, lookup_server_auth};
use betterlite_mcp::credential_contracts::auth_spec::AuthResolution;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;

#[derive(Debug, thiserror::Error)]
pub enum HeaderError {
    #[error(transparent)]
    Upstream(#[from] AuthError),
}

pub struct HeaderInput<'request> {
    pub per_server: Option<&'request ServerAuthHeaders>,
    pub fallback: Option<&'request SecretString>,
    pub oauth: Option<&'request Headers>,
    pub raw: &'request RawHeaders,
    pub auth: Option<&'request UserAPIKeyAuth>,
    pub scope: Option<&'request [MCPServer]>,
    pub diagnostics: Option<&'request SharedAuthDiagnostics>,
}

#[derive(Debug)]
pub enum ServerAuth {
    Headers(Headers),
    Token(SecretString),
}

#[derive(Debug)]
pub struct PreparedHeaders {
    pub auth: Option<ServerAuth>,
    pub extra: Option<Headers>,
}

pub fn prepare_headers(
    server: &MCPServer,
    input: &HeaderInput<'_>,
    context: &mut McpContext,
) -> Result<PreparedHeaders, HeaderError> {
    let selected = input.per_server.and_then(|values| {
        lookup_server_auth(
            values,
            server.fields.alias.as_deref(),
            server.fields.server_name.as_deref(),
            server.fields.access_groups.as_deref().unwrap_or_default(),
        )
    });
    let auth = selected.map_or_else(
        || input.fallback.cloned().map(ServerAuth::Token),
        |values| Some(ServerAuth::Headers(values.clone())),
    );
    let withhold = server.is_client_forwarded_token() && caller_auth_fans_out(server, input.scope);
    let mut extra = forwarded_headers(server, input, withhold)?;
    copy_extra_headers(server, input, withhold, &mut extra)?;
    let result = PreparedHeaders {
        auth,
        extra: extra.filter(|values| !values.is_empty()),
    };
    let resolution = if result.auth.is_some() {
        AuthResolution::PerRequestHeader
    } else if result.extra.is_some() {
        AuthResolution::ExtraHeaders
    } else {
        // Credential resolution runs later; preparing headers cannot claim a stored token was used.
        AuthResolution::Unresolved
    };
    record_auth_resolution(context, &server.fields.server_id, resolution);
    Ok(result)
}

fn forwarded_headers(
    server: &MCPServer,
    input: &HeaderInput<'_>,
    withhold: bool,
) -> Result<Option<Headers>, AuthError> {
    if server.fields.auth_type == Some(MCPAuth::Oauth2) {
        if server.has_client_credentials() {
            return Ok(None);
        }
        if should_strip_caller_auth(server, input.raw, input.auth)? {
            return Ok(input
                .oauth
                .and_then(|values| without_header(values, "Authorization")));
        }
        return Ok(input.oauth.cloned());
    }
    if server.is_client_forwarded_token() && !withhold {
        return client_forwarded_auth_headers(server, input.oauth, input.raw, input.auth);
    }
    Ok(None)
}

fn copy_extra_headers(
    server: &MCPServer,
    input: &HeaderInput<'_>,
    withhold: bool,
    extra: &mut Option<Headers>,
) -> Result<(), AuthError> {
    let Some(names) = &server.fields.extra_headers else {
        return Ok(());
    };
    if input.raw.is_empty() {
        return Ok(());
    }
    let strip = should_strip_caller_auth(server, input.raw, input.auth)?;
    for name in names {
        if name.eq_ignore_ascii_case("authorization") && (strip || withhold) {
            continue;
        }
        let value = input
            .raw
            .iter()
            .rev()
            .find(|(key, _value)| key.eq_ignore_ascii_case(name));
        if let Some((_key, header_value)) = value {
            extra
                .get_or_insert_with(Headers::new)
                .insert(name.clone(), header_value.clone());
        }
    }
    Ok(())
}
