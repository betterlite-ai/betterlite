use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_mcp::server_record::MCPServer;
use indexmap::IndexMap;

use super::oauth2_gate::ensure_oauth2;
use super::ports::{
    AuthorizeArgs, EphemeralDcrClient, OauthFlows, RequestParts, ResolveArgs, RouteAuth,
    SessionLookup,
};
use super::route_auth::route_auth;
use super::wire::{flow_reply_response, query_parameters, request_snapshot};
use super::{MAX_BODY_BYTES, OauthRouteError, OauthRoutes};

// mcp_authorize: the stored or supplied client id, a minted client when none exists, then the flow
pub(crate) async fn authorize_endpoint<Flows, Auth, Sessions>(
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
    let auth = route_auth(&routes, &snapshot, &bytes, &server_id).await?;
    let query = query_parameters(parts.uri.query());
    let Some(redirect_uri) = query.get("redirect_uri") else {
        return Err(OauthRouteError::MissingQuery {
            field: "redirect_uri",
        });
    };
    let server = routes.lookup_server(&server_id, &auth, &snapshot).await?;
    ensure_oauth2(&server).map_err(|rejection| OauthRouteError::NotOAuth2 {
        message: rejection.message,
    })?;
    let (client_id, ephemeral) =
        resolved_client(&routes, &server, &snapshot, &query, redirect_uri).await?;
    let reply = routes
        .flows
        .authorize_with_server(AuthorizeArgs {
            request: &snapshot,
            server: &server,
            client_id: &client_id,
            redirect_uri,
            state: query.get("state").map_or("", String::as_str),
            code_challenge: query.get("code_challenge").map(String::as_str),
            code_challenge_method: query.get("code_challenge_method").map(String::as_str),
            response_type: query.get("response_type").map(String::as_str),
            scope: query.get("scope").map(String::as_str),
            ephemeral_dcr_client: ephemeral.as_ref(),
        })
        .await
        .map_err(|error| OauthRouteError::Flow(Box::new(error)))?;
    Ok(flow_reply_response(reply))
}

// Python's `or`: an empty client_id counts as unset, and a minted client replaces a missing one
async fn resolved_client<Flows, Auth, Sessions>(
    routes: &OauthRoutes<Flows, Auth, Sessions>,
    server: &MCPServer,
    snapshot: &RequestParts,
    query: &IndexMap<String, String>,
    redirect_uri: &str,
) -> Result<(String, Option<EphemeralDcrClient>), OauthRouteError<Sessions::Error>>
where
    Flows: OauthFlows,
    Auth: RouteAuth,
    Sessions: SessionLookup,
{
    let stored_or_supplied = server
        .fields
        .client_id
        .as_deref()
        .filter(|client_id| !client_id.is_empty())
        .or_else(|| {
            query
                .get("client_id")
                .map(String::as_str)
                .filter(|client_id| !client_id.is_empty())
        });
    if let Some(client_id) = stored_or_supplied {
        return Ok((client_id.to_owned(), None));
    }
    let minted = routes
        .flows
        .resolve_ephemeral_dcr_client(ResolveArgs {
            request: snapshot,
            server,
            code_challenge: query.get("code_challenge").map(String::as_str),
            code_challenge_method: query.get("code_challenge_method").map(String::as_str),
            redirect_uri,
        })
        .await
        .map_err(|error| OauthRouteError::Flow(Box::new(error)))?;
    let Some(ephemeral) = minted else {
        return Err(OauthRouteError::MissingClientId);
    };
    if ephemeral.client_id.is_empty() {
        return Err(OauthRouteError::MissingClientId);
    }
    Ok((ephemeral.client_id.clone(), Some(ephemeral)))
}

mod tests;
