use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use betterlite_auth::bearer_credentials::get_bearer_token;
use betterlite_mcp::client_auth_headers::lookup::{ServerAuthHeaders, lookup_server_auth};
use betterlite_mcp::credentials::{AuthValue, strip_auth_scheme};
use betterlite_mcp::registry_reload::ports::ToolListError as ListFailure;
use betterlite_mcp::request_headers::client_headers::{
    AUTHORIZATION_HEADER, MCP_ACCESS_GROUPS_HEADER,
};
use betterlite_mcp::request_headers::raw_headers::DuplicateAuthorization;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::credential_headers::{CREDENTIAL_HEADER_NAMES, REDACTED_VALUE};
use betterlite_server_mcp::mcp::submission_review::CatalogFetchError;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use crate::api::mcp_rest_tools::ScanSettings;
use crate::auth::auth_cached_sessions::session;
use crate::key_headers::extract_key;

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

fn admission_key(headers: &HeaderMap, scan: &ScanSettings) -> Option<SecretString> {
    // The resolved master identity carries an alias, so compare against the key selected at intake.
    let Some(name) = &scan.custom_key_header_name else {
        return extract_key(headers);
    };
    let value = secret(headers.get(name)?);
    Some(get_bearer_token(value.expose_secret()).unwrap_or(value))
}

fn upstream_secret(value: &HeaderValue, admission: Option<&SecretString>) -> Option<SecretString> {
    let candidate = secret(value);
    if admission.is_none() {
        return Some(candidate);
    }
    let text = candidate.expose_secret();
    // MCP accepts mixed-case bearer schemes and extra whitespace that proxy admission does not.
    let bearer = SecretString::from(strip_auth_scheme(text.trim(), "Bearer"));
    if session(Some(&candidate), admission)
        || session(Some(&bearer), admission)
        || session(get_bearer_token(text).as_ref(), admission)
    {
        return None;
    }
    Some(candidate)
}

fn server_headers(headers: &HeaderMap, admission: Option<&SecretString>) -> ServerAuthHeaders {
    let mut servers = ServerAuthHeaders::new();
    for (name, value) in headers {
        if let Some((alias, key)) = server_field(name) {
            let fields = servers.entry(alias.to_owned()).or_default();
            if let Some(upstream) = upstream_secret(value, admission) {
                fields.insert(key.to_owned(), upstream);
            }
        }
    }
    servers
}

pub(super) fn resolve(
    headers: &HeaderMap,
    server: &MCPServer,
    scan: &ScanSettings,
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
    let admission = admission_key(headers, scan);
    let per_server = server_headers(headers, admission.as_ref());
    let fields = &server.fields;
    let selected = lookup_server_auth(
        &per_server,
        fields.alias.as_deref(),
        fields.server_name.as_deref(),
        fields.access_groups.as_deref().unwrap_or_default(),
    );
    if let Some(overrides) = selected.filter(|values| !values.is_empty()) {
        return Ok(Some(AuthValue::Headers(overrides.clone())));
    }
    // Headers.get selects the first occurrence, before the REST request collapses duplicates.
    let shared = headers.get(&scan.client_side_auth_header_name);
    if let Some(value) = shared.and_then(|header| upstream_secret(header, admission.as_ref())) {
        return Ok(Some(AuthValue::Text(value)));
    }
    // A present but empty override skips JWT signing while allowing stored credential resolution.
    Ok((selected.is_some() || shared.is_some()).then(|| AuthValue::Headers(BTreeMap::new())))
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

pub(super) fn raw(
    headers: &HeaderMap,
    master: Option<&SecretString>,
) -> Vec<(String, SecretString)> {
    headers
        .keys()
        .filter_map(|name| {
            let value = upstream_secret(headers.get(name)?, master)?;
            Some((name.as_str().to_owned(), value))
        })
        .collect()
}
