use std::collections::BTreeMap;

use axum::http::header;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::registry::lookup::ServerLookups as _;
use chrono::Utc;
use secrecy::ExposeSecret as _;

use super::OauthRouteError;
use super::OauthRoutes;
use super::cookie_auth::{decode_session_cookie, session_cookie};
use super::ports::{OauthFlows, RequestParts, RouteAuth, SessionLookup};
use super::wire::{header_text, populated_request_data, read_oauth_body, request_route};

// _mcp_oauth_user_api_key_auth: the header, then the login cookie, then the anonymous PKCE arms
pub(crate) async fn route_auth<Flows, Auth, Sessions>(
    routes: &OauthRoutes<Flows, Auth, Sessions>,
    request: &RequestParts,
    bytes: &[u8],
    server_id: &str,
) -> Result<UserAPIKeyAuth, OauthRouteError<Sessions::Error>>
where
    Flows: OauthFlows,
    Auth: RouteAuth,
    Sessions: SessionLookup,
{
    let api_key = caller_key(routes, request);
    if api_key.is_empty()
        && let Some(anonymous) = anonymous_delegate_auth(routes, request, bytes, server_id).await?
    {
        return Ok(anonymous);
    }
    let body = read_oauth_body(request, bytes).map_err(OauthRouteError::Body)?;
    let request_data =
        populated_request_data(body, request, server_id).map_err(OauthRouteError::Json)?;
    routes
        .route_auth
        .authenticate(request, &api_key, &request_data)
        .await
        .map_err(|failure| OauthRouteError::Auth(Box::new(failure)))
}

// the Authorization header is passed through untouched; the UI login cookie lends its key as a bearer key
fn caller_key<Flows, Auth, Sessions>(
    routes: &OauthRoutes<Flows, Auth, Sessions>,
    request: &RequestParts,
) -> String
where
    Flows: OauthFlows,
    Auth: RouteAuth,
    Sessions: SessionLookup,
{
    let header_key =
        header_text(&request.headers, header::AUTHORIZATION.as_str()).unwrap_or_default();
    if !header_key.is_empty() {
        return header_key;
    }
    let master = routes
        .master_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty());
    let stored_cookie = session_cookie(&request.headers).filter(|value| !value.is_empty());
    let (Some(master_key), Some(cookie)) = (master, stored_cookie) else {
        return String::new();
    };
    decode_session_cookie(&cookie, master_key, routes.clock.now().with_timezone(&Utc))
        .map_or_else(String::new, |key| format!("Bearer {key}"))
}

// the delegate arm: a PKCE browser flow with no LiteLLM session, and only the authorization_code grant
async fn anonymous_delegate_auth<Flows, Auth, Sessions>(
    routes: &OauthRoutes<Flows, Auth, Sessions>,
    request: &RequestParts,
    bytes: &[u8],
    server_id: &str,
) -> Result<Option<UserAPIKeyAuth>, OauthRouteError<Sessions::Error>>
where
    Flows: OauthFlows,
    Auth: RouteAuth,
    Sessions: SessionLookup,
{
    if !delegates_to_upstream(routes, server_id).await {
        return Ok(None);
    }
    if !request_route(request)
        .trim_end_matches('/')
        .to_lowercase()
        .ends_with("/token")
    {
        return UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
            .map_err(OauthRouteError::Anonymous)
            .map(Some);
    }
    let body = read_oauth_body(request, bytes).map_err(OauthRouteError::Body)?;
    let authorization_code =
        body.get("grant_type").and_then(|value| value.as_str()) == Some("authorization_code");
    if !authorization_code {
        return Ok(None);
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .map_err(OauthRouteError::Anonymous)
        .map(Some)
}

// LiteLLM looks the server up by id, then by name, before it trusts the delegate flags
async fn delegates_to_upstream<Flows, Auth, Sessions>(
    routes: &OauthRoutes<Flows, Auth, Sessions>,
    server_id: &str,
) -> bool
where
    Flows: OauthFlows,
    Auth: RouteAuth,
    Sessions: SessionLookup,
{
    if server_id.is_empty() {
        return false;
    }
    {
        let registry = routes.registry.read().await;
        registry
            .server_by_id(server_id, None)
            .or_else(|| registry.server_by_name(server_id, None))
            .is_some_and(|found| {
                found.needs_user_oauth_token() && found.fields.delegate_auth_to_upstream
            })
    }
}

mod tests;
