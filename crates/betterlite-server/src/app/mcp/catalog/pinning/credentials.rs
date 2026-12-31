use std::sync::Arc;

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use betterlite_mcp::client_auth_headers::lookup::{ServerAuthHeaders, lookup_server_auth};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::registry_reload::ports::ToolListError as ListFailure;
use betterlite_mcp::request_headers::client_headers::{
    AUTHORIZATION_HEADER, MCP_ACCESS_GROUPS_HEADER,
};
use betterlite_mcp::request_headers::raw_headers::DuplicateAuthorization;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::credential_headers::{CREDENTIAL_HEADER_NAMES, REDACTED_VALUE};
use betterlite_server_mcp::mcp::submission_review::CatalogFetchError;
use secrecy::SecretString;
use thiserror::Error;

use crate::api::mcp_rest_tools::ScanSettings;

#[derive(Debug, Error)]
enum CredentialError {
    #[error("{0}")]
    Duplicate(#[source] DuplicateAuthorization),
}

fn secret(value: &HeaderValue) -> SecretString {
    if let Ok(ascii) = value.to_str() {
        return SecretString::from(ascii);
    }
    // Starlette reads Latin-1. Size the final secret buffer before decoding to avoid reallocations.
    let characters = value.as_bytes().iter().copied().map(char::from);
    let mut decoded = String::with_capacity(characters.clone().map(char::len_utf8).sum());
    decoded.extend(characters);
    SecretString::from(decoded)
}

fn server_field(name: &HeaderName) -> Option<(&str, &str)> {
    let field = name.as_str();
    if field == MCP_ACCESS_GROUPS_HEADER {
        return None;
    }
    let (alias, key) = field.strip_prefix("x-mcp-")?.split_once('-')?;
    let upstream = match key {
        "authorization" => AUTHORIZATION_HEADER,
        other => other,
    };
    Some((alias, upstream))
}

fn server_headers(headers: &HeaderMap) -> ServerAuthHeaders {
    let mut servers = ServerAuthHeaders::new();
    for (name, value) in headers {
        if let Some((alias, key)) = server_field(name) {
            servers
                .entry(alias.to_owned())
                .or_default()
                .insert(key.to_owned(), secret(value));
        }
    }
    servers
}

pub(super) fn resolve(
    headers: &HeaderMap,
    server: &MCPServer,
    shared: &str,
) -> Result<Option<AuthValue>, CatalogFetchError> {
    if headers
        .get_all(header::AUTHORIZATION)
        .iter()
        .nth(1)
        .is_some()
    {
        return Err(CatalogFetchError::Exception {
            status: DuplicateAuthorization::STATUS,
            message: DuplicateAuthorization.to_string(),
            source: ListFailure::Listing(Arc::new(CredentialError::Duplicate(
                DuplicateAuthorization,
            ))),
        });
    }
    let per_server = server_headers(headers);
    let fields = &server.fields;
    let selected = lookup_server_auth(
        &per_server,
        fields.alias.as_deref(),
        fields.server_name.as_deref(),
        fields.access_groups.as_deref().unwrap_or_default(),
    );
    // Headers.get selects the first occurrence, before the REST request collapses duplicates.
    Ok(selected
        .cloned()
        .map(AuthValue::Headers)
        .or_else(|| headers.get(shared).map(secret).map(AuthValue::Text)))
}

fn reserved(name: &str, scan: &ScanSettings) -> bool {
    name.starts_with("x-mcp-")
        || name.eq_ignore_ascii_case(&scan.client_side_auth_header_name)
        || scan
            .custom_key_header_name
            .as_ref()
            .is_some_and(|key| key.eq_ignore_ascii_case(name))
}

fn placeholder(name: &str, value: &HeaderValue) -> Option<&'static [u8]> {
    match name {
        "cookie" | "proxy-authorization" => Some(REDACTED_VALUE.as_bytes()),
        "authorization" => {
            // The catalog sanitizer needs only the OAuth prefix to retain a redacted placeholder.
            const OAUTH_PREFIX: &[u8] = b"sk-ant-oat";
            let bytes = value.as_bytes();
            let token = bytes.strip_prefix(b"Bearer ").unwrap_or(bytes);
            token.starts_with(OAUTH_PREFIX).then_some(OAUTH_PREFIX)
        }
        _ => None,
    }
}

pub(super) fn metadata<'request>(
    field: &HeaderName,
    value: &'request HeaderValue,
    scan: &ScanSettings,
) -> Option<&'request [u8]> {
    let name = field.as_str();
    if reserved(name, scan) {
        return None;
    }
    if CREDENTIAL_HEADER_NAMES.contains(&name) {
        return placeholder(name, value);
    }
    // The REST helper also derives the trusted client address and request origin from these fields.
    if matches!(
        name,
        "host" | "x-forwarded-for" | "x-forwarded-proto" | "x-forwarded-host" | "x-forwarded-port"
    ) {
        return Some(value.as_bytes());
    }
    let identity = scan
        .identity_header_names
        .iter()
        .any(|key| key.eq_ignore_ascii_case(name));
    let credential = scan
        .upstream_credential_names
        .iter()
        .any(|key| key.eq_ignore_ascii_case(name));
    (identity || !credential).then_some(value.as_bytes())
}

pub(super) fn raw(headers: &HeaderMap) -> Vec<(String, SecretString)> {
    headers
        .keys()
        .filter_map(|name| {
            let value = headers.get(name)?;
            Some((name.as_str().to_owned(), secret(value)))
        })
        .collect()
}
