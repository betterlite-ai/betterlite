use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, header};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::client_auth_headers::lookup::lookup_server_auth;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::registry_reload::ports::ToolListError as ListFailure;
use betterlite_mcp::request_headers::client_headers::server_auth_headers;
use betterlite_mcp::request_headers::raw_headers::{DuplicateAuthorization, RawHeaders};
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::credential_headers::CREDENTIAL_HEADER_NAMES;
use betterlite_server_mcp::mcp::ops_auth::byok::{ByokChecks, ByokError, DatabaseRead, Lookup};
use betterlite_server_mcp::mcp::submission_review::CatalogFetchError;
use secrecy::SecretString;
use thiserror::Error;

use super::super::Catalog;
use crate::api::mcp_rest_tools::ScanSettings;

#[derive(Debug, Error)]
enum CredentialError {
    #[error("MCP credential lookup failed")]
    Byok(#[source] ByokError),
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

pub(super) async fn resolve(
    catalog: &Catalog,
    server: &MCPServer,
    caller: &UserAPIKeyAuth,
    headers: &HeaderMap,
    shared: &str,
) -> Result<Option<AuthValue>, CatalogFetchError> {
    let provided =
        supplied(headers, server, shared).map_err(|error| CatalogFetchError::Exception {
            status: DuplicateAuthorization::STATUS,
            message: error.to_string(),
            source: ListFailure::Listing(Arc::new(CredentialError::Duplicate(error))),
        })?;
    if provided.is_some()
        || !server.fields.is_byok
        || server.fields.auth_type == Some(MCPAuth::Oauth2)
    {
        return Ok(provided);
    }
    stored(catalog, server, caller).await
}

async fn stored(
    catalog: &Catalog,
    server: &MCPServer,
    caller: &UserAPIKeyAuth,
) -> Result<Option<AuthValue>, CatalogFetchError> {
    let core = &catalog.mcp.core;
    let table = catalog.table().ok();
    let database = table.as_ref().map(|rows| DatabaseRead {
        rows,
        cipher: &core.registry.parts.cipher,
    });
    let checks = ByokChecks {
        database: database.as_ref(),
        cache: &core.registry.byok_credentials,
        proxy_base_url: core.settings.proxy_base_url.as_deref().unwrap_or_default(),
        root_path: "",
    };
    let user = key_identity(caller).user_id;
    let result = checks
        .lookup(server, user)
        .await
        .map_err(|error| CatalogFetchError::Failed {
            source: ListFailure::Listing(Arc::new(CredentialError::Byok(error))),
        })?;
    match result {
        Lookup::Credential(token) => Ok(token.map(AuthValue::Text)),
        Lookup::NotRequired | Lookup::IdentityMissing | Lookup::Unavailable => Ok(None),
    }
}

pub(super) fn forwarded_names(
    server: &MCPServer,
    scan: &ScanSettings,
    auth: Option<&AuthValue>,
) -> Vec<String> {
    let mut extra = Vec::new();
    for name in server.fields.extra_headers.iter().flatten() {
        let key = name.to_ascii_lowercase();
        if reserved(&key, scan) || CREDENTIAL_HEADER_NAMES.contains(&key.as_str()) {
            continue;
        }
        if let Some(AuthValue::Headers(selected)) = auth
            && selected
                .keys()
                .any(|field| field.eq_ignore_ascii_case(name))
        {
            continue;
        }
        extra.push(name.clone());
    }
    extra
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
