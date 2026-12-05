use std::collections::BTreeMap;

use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::mcp_stored_contracts::pinned::{MCPInfo, PinnedError};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::mcp_preview::STAGED_AUTH_VALUE_AUTH_TYPES;
use betterlite_mcp::mcp_preview::prepare::Headers;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::request_headers::client_headers::{LITELLM_API_KEY_HEADER, oauth2_headers};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::server_oauth::basics::UPSTREAM_DISCOVERY_AUTH_TYPES;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_mcp::server_record::MCPServer;
use url::Url;

// ast-grep-ignore: no-long-names - B4717 owns this public function name.
use crate::mcp::management_visibility::inherit_credentials_from_existing_server as inherit_credentials;

pub mod client;
pub mod openapi;
mod tests;

pub struct StagedPreview {
    pub request: NewMCPServerRequest,
    pub mcp_auth_header: Option<AuthValue>,
    pub oauth2_headers: Option<Headers>,
}

#[derive(Debug, thiserror::Error)]
pub enum StageError {
    #[error("could not read preview metadata")]
    Json(#[from] serde_json::Error),
    #[error("invalid preview metadata")]
    Metadata(#[from] PinnedError),
}

#[must_use]
pub fn preview_origin(url: Option<&str>) -> Option<(String, String, Option<u16>)> {
    let parsed = Url::parse(url?).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    Some((
        parsed.scheme().to_owned(),
        parsed.host_str()?.to_owned(),
        parsed.port(),
    ))
}

pub fn stage_server_test(
    request: NewMCPServerRequest,
    headers: &RawHeaders,
    registry: &ServerRegistry,
) -> Result<StagedPreview, StageError> {
    let saved = request
        .server_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .and_then(|id| registry.server_by_id(id, None));
    let secret_type = request.auth_type.is_some_and(|auth| {
        STAGED_AUTH_VALUE_AUTH_TYPES
            .iter()
            .any(|name| name.parse() == Ok(auth))
    });
    let saved_origin = saved.and_then(|server| preview_origin(server.fields.url.as_deref()));
    let mut staged_request = if !secret_type
        || (saved_origin.is_some() && saved_origin == preview_origin(request.url.as_deref()))
    {
        inherit_credentials(&request, registry)
    } else {
        request
    };
    let mcp_auth_header = if secret_type {
        staged_request
            .credentials
            .as_ref()
            .and_then(|creds| creds.auth_value.as_ref()?.as_ref())
            .map(|secret| AuthValue::Text(secret.0.clone()))
    } else {
        None
    };
    let oauth_headers = preview_oauth_headers(&staged_request, headers);
    stamp_protocol(&mut staged_request, saved)?;
    Ok(StagedPreview {
        request: staged_request,
        mcp_auth_header,
        oauth2_headers: oauth_headers,
    })
}

fn stamp_protocol(
    request: &mut NewMCPServerRequest,
    saved: Option<&MCPServer>,
) -> Result<(), StageError> {
    let Some(server) = saved else {
        return Ok(());
    };
    let mut metadata: BTreeMap<String, JsonValue> = match &request.mcp_info {
        Some(info) => serde_json::from_str(&serde_json::to_string(info)?)?,
        None => BTreeMap::new(),
    };
    if metadata.contains_key("protocol_version") {
        return Ok(());
    }
    let protocol = serde_json::from_str(&serde_json::to_string(&server.fields.protocol_version)?)?;
    metadata.insert("protocol_version".to_owned(), protocol);
    request.mcp_info = Some(MCPInfo::try_from(metadata)?);
    Ok(())
}

fn preview_oauth_headers(
    staged_request: &NewMCPServerRequest,
    headers: &RawHeaders,
) -> Option<Headers> {
    // Without the primary x-litellm-api-key header, Authorization is the caller's LiteLLM key and must never be forwarded upstream.
    if staged_request
        .auth_type
        .is_some_and(|auth| UPSTREAM_DISCOVERY_AUTH_TYPES.contains(&auth))
        && headers
            .lookup(LITELLM_API_KEY_HEADER)
            .is_some_and(|value| !value.is_empty())
    {
        Some(oauth2_headers(headers))
    } else {
        None
    }
}
