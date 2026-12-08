use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;

use super::oauth2_gate::ensure_oauth2;
use super::ports::{
    FlowReply, OauthFlows, RequestParts, RouteAuth, SealedCode, SessionLookup, TokenArgs,
};
use super::route_auth::route_auth;
use super::wire::{flow_reply_response, request_snapshot};
use super::{MAX_BODY_BYTES, OauthRouteError, OauthRoutes};
use betterlite_server_base::request_form::{
    URLENCODED_FORM_CONTENT_TYPES, last_value, read_form, validation_body,
};

// the token form after FastAPI's required-field check, so the argument mapping cannot lose grant_type
struct TokenForm<'form> {
    parts: &'form FormParts,
    grant_type: &'form str,
}

// the caller's client_id, secret and auth method: the sealed ones when sealed, else the form ones
struct TokenCaller<'caller> {
    code: Option<&'caller str>,
    redirect_uri: Option<&'caller str>,
    client_id: Option<&'caller str>,
    client_secret: Option<&'caller SecretString>,
    auth_method: Option<&'caller str>,
}

// mcp_token: the sealed passthrough code for authorization_code, the form values otherwise
pub(crate) async fn token_endpoint<Flows, Auth, Sessions>(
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
    let form = read_form(
        Request::from_parts(parts, Body::from(bytes)),
        URLENCODED_FORM_CONTENT_TYPES,
    )
    .await
    .map_err(OauthRouteError::FormRejected)?;
    let Some(grant_type) = last_value(&form, "grant_type") else {
        return Err(OauthRouteError::Form(validation_body(&["grant_type"])));
    };
    let token_form = TokenForm {
        parts: &form,
        grant_type,
    };
    let server = routes.lookup_server(&server_id, &auth, &snapshot).await?;
    ensure_oauth2(&server).map_err(|rejection| OauthRouteError::NotOAuth2 {
        message: rejection.message,
    })?;
    let sealed = if grant_type == "authorization_code" {
        routes
            .flows
            .redeem_passthrough_code(
                last_value(&form, "code"),
                &server,
                last_value(&form, "code_verifier"),
            )
            .map_err(|error| OauthRouteError::Flow(Box::new(error)))?
    } else {
        None
    };
    let reply = exchange_token(&routes, &snapshot, &server, &token_form, sealed.as_ref()).await?;
    Ok(flow_reply_response(reply))
}

async fn exchange_token<Flows, Auth, Sessions>(
    routes: &OauthRoutes<Flows, Auth, Sessions>,
    snapshot: &RequestParts,
    server: &MCPServer,
    form: &TokenForm<'_>,
    sealed: Option<&SealedCode>,
) -> Result<FlowReply, OauthRouteError<Sessions::Error>>
where
    Flows: OauthFlows,
    Auth: RouteAuth,
    Sessions: SessionLookup,
{
    let form_secret =
        last_value(form.parts, "client_secret").map(|secret| SecretString::from(secret.to_owned()));
    let caller = caller_values(form.parts, sealed, form_secret.as_ref());
    let redirect_uri = match sealed {
        Some(_) => Some(format!(
            "{}/callback",
            routes.flows.request_base_url(snapshot)
        )),
        None => caller.redirect_uri.map(str::to_owned),
    };
    let Some(client_id) = server
        .fields
        .client_id
        .as_deref()
        .filter(|client_id| !client_id.is_empty())
        .or_else(|| caller.client_id.filter(|client_id| !client_id.is_empty()))
    else {
        return Err(OauthRouteError::MissingClientId);
    };
    routes
        .flows
        .exchange_token_with_server(TokenArgs {
            request: snapshot,
            server,
            grant_type: form.grant_type,
            code: caller.code,
            redirect_uri: redirect_uri.as_deref(),
            client_id,
            client_secret: caller.client_secret,
            code_verifier: last_value(form.parts, "code_verifier"),
            refresh_token: last_value(form.parts, "refresh_token"),
            scope: last_value(form.parts, "scope"),
            // ast-grep-ignore: no-long-names - the token argument struct carries LiteLLM's keyword name
            client_token_endpoint_auth_method: caller.auth_method,
        })
        .await
        .map_err(|error| OauthRouteError::Flow(Box::new(error)))
}

fn caller_values<'caller>(
    parts: &'caller FormParts,
    sealed: Option<&'caller SealedCode>,
    form_secret: Option<&'caller SecretString>,
) -> TokenCaller<'caller> {
    if let Some(stored) = sealed {
        return TokenCaller {
            code: Some(stored.upstream_code.as_str()),
            redirect_uri: None,
            client_id: stored.client_id.as_deref(),
            client_secret: stored.client_secret.as_ref(),
            auth_method: stored.token_endpoint_auth_method.as_deref(),
        };
    }
    TokenCaller {
        code: last_value(parts, "code"),
        redirect_uri: last_value(parts, "redirect_uri"),
        client_id: last_value(parts, "client_id"),
        client_secret: form_secret,
        auth_method: None,
    }
}

mod tests;
