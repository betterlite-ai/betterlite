use axum::http::StatusCode;
use betterlite_mcp::redirect_trust::shape::{INVALID_REQUEST, RedirectUriRejected};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::DiscoveryJoin;
use crate::mcp::oauth_routes::ports::FlowError;

const PKCE_REQUIRED: &str = "This server requires PKCE: send code_challenge with code_challenge_method=S256 on the authorization request";

// _raise_if_not_oauth2's 400 body: the error tag, then the message the gate built.
#[must_use]
pub fn server_not_oauth2(message: String) -> FlowError {
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        Json::Text("server_not_oauth2".to_owned()),
    );
    detail.insert("message".to_owned(), Json::Text(message));
    FlowError {
        status: StatusCode::BAD_REQUEST,
        detail: Json::Object(detail),
    }
}

// The 400 detail for an unresolved OAuth endpoint, naming the likely cause for this server's shape.
#[must_use]
pub fn endpoint_not_configured_detail(
    server: &MCPServer,
    label: &str,
    manual_remedy: &str,
    issuer_remedy: &str,
) -> String {
    let prefix = format!("MCP server {label} is not configured. ");
    if server.fields.issuer_is_anchored {
        return format!(
            "{prefix}Endpoint discovery anchored on the configured Issuer (RFC 8414) failed or its metadata did not include this endpoint; check the proxy logs for 'MCP OAuth' warnings from server load, verify the Issuer, or {manual_remedy}."
        );
    }
    if server
        .fields
        .url
        .as_deref()
        .is_some_and(|url| !url.is_empty())
    {
        return format!(
            "{prefix}OAuth endpoint discovery against the configured server url did not resolve it; the url may be misconfigured. Check the proxy logs for 'MCP OAuth' warnings from server load, verify the server url, or {manual_remedy}, or {issuer_remedy}."
        );
    }
    format!(
        "{prefix}Servers with no url (OpenAPI spec or stdio) run no resource discovery, so {manual_remedy}, or {issuer_remedy}."
    )
}

// _register_flow_needed_endpoint: a clientless DCR bridge missing its registration url joins discovery first.
#[must_use]
pub fn register_needed_endpoint(server: &MCPServer) -> Option<String> {
    if needs_discovery_join(server) {
        return None;
    }
    server.effective_authorization_url().map(str::to_owned)
}

// _token_flow_needed_endpoint: the same server shape needs its registration url before the token arm picks.
#[must_use]
pub fn token_needed_endpoint(server: &MCPServer) -> Option<String> {
    if needs_discovery_join(server) {
        return None;
    }
    server.effective_token_url().map(str::to_owned)
}

fn needs_discovery_join(server: &MCPServer) -> bool {
    server.is_dcr_bridge()
        && !server
            .fields
            .client_id
            .as_deref()
            .is_some_and(|client_id| !client_id.is_empty())
        && server.effective_registration_url().is_none()
}

// _server_with_oauth_endpoints: join deferred discovery only when the endpoint this caller needs is missing.
pub async fn server_with_endpoints<Join, Needed>(
    join: &Join,
    server: MCPServer,
    needed: Needed,
) -> Result<MCPServer, FlowError>
where
    Join: DiscoveryJoin,
    Needed: Fn(&MCPServer) -> Option<String>,
{
    if needed(&server).is_some() {
        return Ok(server);
    }
    join.ensure_endpoints(&server).await
}

// _dcr_bridge_relays_client_registration: the upstream holds the client's own registration.
#[must_use]
pub fn bridge_relays_registration(server: &MCPServer) -> bool {
    server.is_dcr_bridge()
        && server.effective_registration_url().is_some()
        && !server
            .fields
            .client_id
            .as_deref()
            .is_some_and(|client_id| !client_id.is_empty())
}

// _require_s256_pkce: the DCR bridge serves public clients, so no challenge or a non-S256 method is refused.
pub fn require_s256(
    code_challenge: Option<&str>,
    code_challenge_method: Option<&str>,
) -> Result<(String, String), FlowError> {
    let present = code_challenge.filter(|challenge| !challenge.is_empty());
    if let (Some(challenge), Some("S256")) = (present, code_challenge_method) {
        return Ok((challenge.to_owned(), "S256".to_owned()));
    }
    Err(FlowError {
        status: StatusCode::BAD_REQUEST,
        detail: Json::Text(PKCE_REQUIRED.to_owned()),
    })
}

// validate_trusted_redirect_uri's rejection in the shape FastAPI writes an HTTPException detail as.
#[must_use]
pub fn redirect_rejection(rejection: &RedirectUriRejected) -> FlowError {
    let mut detail = IndexMap::new();
    detail.insert("error".to_owned(), Json::Text(INVALID_REQUEST.to_owned()));
    detail.insert(
        "error_description".to_owned(),
        Json::Text(rejection.description.clone()),
    );
    if let Some(hint) = &rejection.hint {
        detail.insert("hint".to_owned(), Json::Text(hint.clone()));
    }
    if let Some(redirect_uri) = &rejection.redirect_uri {
        detail.insert("redirect_uri".to_owned(), Json::Text(redirect_uri.clone()));
    }
    FlowError {
        status: RedirectUriRejected::STATUS,
        detail: Json::Object(detail),
    }
}

mod tests;
