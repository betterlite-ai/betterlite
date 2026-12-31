use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, header};
use betterlite_mcp::client_auth_headers::lookup::lookup_server_auth;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::registry_reload::ports::ToolListError as ListFailure;
use betterlite_mcp::request_headers::client_headers::server_auth_headers;
use betterlite_mcp::request_headers::raw_headers::{DuplicateAuthorization, RawHeaders};
use betterlite_mcp::server_record::MCPServer;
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
    // Starlette reads header bytes as Latin-1.
    SecretString::from(
        value
            .as_bytes()
            .iter()
            .copied()
            .map(char::from)
            .collect::<String>(),
    )
}

fn supplied(
    headers: &HeaderMap,
    server: &MCPServer,
    shared: &str,
) -> Result<Option<AuthValue>, DuplicateAuthorization> {
    let pairs: Vec<_> = headers
        .iter()
        .filter(|(name, _)| *name == header::AUTHORIZATION || name.as_str().starts_with("x-mcp-"))
        .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
        .collect();
    let per_server = server_auth_headers(&RawHeaders::from_pairs(&pairs)?);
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

pub(super) fn resolve(
    headers: &HeaderMap,
    server: &MCPServer,
    shared: &str,
) -> Result<Option<AuthValue>, CatalogFetchError> {
    supplied(headers, server, shared).map_err(|error| CatalogFetchError::Exception {
        status: DuplicateAuthorization::STATUS,
        message: error.to_string(),
        source: ListFailure::Listing(Arc::new(CredentialError::Duplicate(error))),
    })
}

fn reserved(name: &str, scan: &ScanSettings) -> bool {
    name.starts_with("x-mcp-")
        || name.eq_ignore_ascii_case(&scan.client_side_auth_header_name)
        || scan
            .custom_key_header_name
            .as_ref()
            .is_some_and(|key| key.eq_ignore_ascii_case(name))
}

pub(super) fn metadata(name: &str, scan: &ScanSettings) -> bool {
    // The REST helper also derives the trusted client address and request origin from these fields.
    if matches!(
        name,
        "host" | "x-forwarded-for" | "x-forwarded-proto" | "x-forwarded-host"
    ) {
        return true;
    }
    if reserved(name, scan) {
        return false;
    }
    scan.identity_header_names
        .iter()
        .any(|key| key.eq_ignore_ascii_case(name))
        || !scan
            .upstream_credential_names
            .iter()
            .any(|key| key.eq_ignore_ascii_case(name))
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
