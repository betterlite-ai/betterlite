use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject as BodyObject;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_core::api::request_destination::RequestData;
use secrecy::ExposeSecret as _;
use thiserror::Error;

use super::ports::{OauthFlows, RegisterArgs, RequestParts, RouteAuth, SessionLookup};
use super::wire::{flow_reply_response, populated_request_data, read_oauth_body, request_snapshot};
use super::{MAX_BODY_BYTES, OauthRouteError, OauthRoutes};
use crate::auth::auth_key_lookup::key_headers::extract_key;
use crate::mcp::management_visibility::user_is_full_admin;

// the body fields the register flow reads, with Python's .get defaults and explicit nulls kept
pub(crate) struct RegisterValues<'body> {
    pub(crate) client_name: Option<&'body str>,
    pub(crate) grant_types: Option<&'body [JsonValue]>,
    pub(crate) response_types: Option<&'body [JsonValue]>,
    pub(crate) token_endpoint_auth_method: Option<&'body str>,
    pub(crate) client_redirect_uris: Option<Vec<String>>,
}

// mcp_register: the plain key dependency, then the body's defaults and the client's redirect uris
pub(crate) async fn register_endpoint<Flows, Auth, Sessions>(
    State(routes): State<Arc<OauthRoutes<Flows, Auth, Sessions>>>,
    Path(server_id): Path<String>,
    request: Request,
) -> Result<Response, OauthRouteError<Sessions::Error>>
where
    Flows: OauthFlows + 'static,
    Auth: RouteAuth + 'static,
    Sessions: SessionLookup + 'static,
{
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_error| OauthRouteError::BodyTooLarge)?;
    let snapshot = request_snapshot(&parts);
    // user_api_key_auth authenticates on the deferred body, then raises a parse failure before the endpoint runs
    let parsed = read_oauth_body(&snapshot, &bytes);
    let authenticated = plain_key_auth(&routes, &snapshot, &parsed, &server_id).await;
    let data = parsed.map_err(OauthRouteError::Body)?;
    let auth = authenticated?;
    let server = routes.lookup_server(&server_id, &auth, &snapshot).await?;
    let client_redirect_uris = routes
        .flows
        .client_supplied_redirect_uris(data.get("redirect_uris"));
    let values = register_values(&data, client_redirect_uris).map_err(|error| {
        OauthRouteError::WrongType {
            field: error.field,
            expected: error.expected,
        }
    })?;
    let reply = routes
        .flows
        .register_client_with_server(RegisterArgs {
            request: &snapshot,
            server: &server,
            client_name: values.client_name,
            grant_types: values.grant_types,
            response_types: values.response_types,
            token_endpoint_auth_method: values.token_endpoint_auth_method,
            fallback_client_id: &server_id,
            persist_credentials: user_is_full_admin(&auth),
            client_redirect_uris: values.client_redirect_uris.as_deref(),
        })
        .await
        .map_err(|error| OauthRouteError::Flow(Box::new(error)))?;
    Ok(flow_reply_response(reply))
}

// the plain user_api_key_auth dependency: key headers only, no cookie and no anonymous PKCE arm
async fn plain_key_auth<Flows, Auth, Sessions>(
    routes: &OauthRoutes<Flows, Auth, Sessions>,
    snapshot: &RequestParts,
    parsed: &Result<BodyObject, RequestBodyError>,
    server_id: &str,
) -> Result<UserAPIKeyAuth, OauthRouteError<Sessions::Error>>
where
    Flows: OauthFlows,
    Auth: RouteAuth,
    Sessions: SessionLookup,
{
    let api_key = extract_key(&snapshot.headers)
        .map_or_else(String::new, |key| key.expose_secret().to_owned());
    let request_data = match parsed {
        Ok(body) => populated_request_data(body.clone(), snapshot, server_id)
            .map_err(OauthRouteError::Json)?,
        Err(_error) => RequestData::new(),
    };
    routes
        .route_auth
        .authenticate(snapshot, &api_key, &request_data)
        .await
        .map_err(|failure| OauthRouteError::Auth(Box::new(failure)))
}

// the body's defaults and the client's redirect uris, shared by the cookie-auth and key-auth register routes
pub(crate) fn register_values<'body>(
    data: &'body BodyObject,
    client_redirect_uris: Option<Vec<String>>,
) -> Result<RegisterValues<'body>, FieldMismatch> {
    Ok(RegisterValues {
        client_name: text_field(data, "client_name", "")?,
        grant_types: list_field(data, "grant_types")?,
        response_types: list_field(data, "response_types")?,
        token_endpoint_auth_method: text_field(data, "token_endpoint_auth_method", "")?,
        client_redirect_uris,
    })
}

// data.get(field, default): an absent key takes the default list, an explicit null stays null
fn list_field<'body>(
    data: &'body BodyObject,
    field: &'static str,
) -> Result<Option<&'body [JsonValue]>, FieldMismatch> {
    match data.get(field) {
        None => Ok(Some(&[])),
        Some(value) if value.is_null() => Ok(None),
        Some(value) => value
            .as_array()
            .map(|items| Some(items.as_slice()))
            .ok_or(FieldMismatch {
                field,
                expected: "a list",
            }),
    }
}

fn text_field<'body>(
    data: &'body BodyObject,
    field: &'static str,
    default: &'body str,
) -> Result<Option<&'body str>, FieldMismatch> {
    let Some(value) = data.get(field) else {
        return Ok(Some(default));
    };
    if value.is_null() {
        return Ok(None);
    }
    value.as_str().map(Some).ok_or(FieldMismatch {
        field,
        expected: "a string",
    })
}

#[derive(Debug, Error)]
#[error("the {field} field must be {expected}")]
pub(crate) struct FieldMismatch {
    pub(crate) field: &'static str,
    pub(crate) expected: &'static str,
}

mod tests;
