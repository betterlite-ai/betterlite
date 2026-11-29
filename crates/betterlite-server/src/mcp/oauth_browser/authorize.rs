use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_mcp::gateway_authorize::authorize::native::{
    NativeClientAuthorize, native_client_authorize,
};
use betterlite_mcp::gateway_authorize::authorize::{AggregateAuthorize, AuthorizeRequest};
use betterlite_mcp::gateway_authorize::reply::{FlowTokenSource, RenderConsentPage, RequestView};
use betterlite_mcp::gateway_authorize::scope::is_proxy_api_resource;
use betterlite_mcp::gateway_dcr::models::is_gateway_dcr_client_id;
use betterlite_mcp::gateway_dcr::ports::{LookupConsentTeams, LookupServerReachability};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json as WireJson;
use indexmap::IndexMap;

use super::ports::{CredentialRead, RedirectTrust, SessionReader};
use super::reply::{self, QueryValues, non_empty};
use super::{OauthBrowser, OauthBrowserError, detail_object, find_server};
use crate::mcp::oauth_routes::oauth2_gate::ensure_oauth2;
use crate::mcp::oauth_routes::ports::{AuthorizeArgs, OauthFlows, RequestParts};

const CLIENT_ID_REQUIRED: &str = "client_id is required but was not supplied and is not stored on the MCP server record. Provide client_id as a query parameter or configure it on the server.";
const SERVER_NOT_FOUND: &str = "MCP server not found";

struct AuthorizeQuery {
    redirect_uri: String,
    client_id: Option<String>,
    state: String,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    response_type: Option<String>,
    scope: Option<String>,
    resource: Option<String>,
}

struct AuthorizeCall<'call> {
    parts: &'call RequestParts,
    view: &'call RequestView,
    query: &'call AuthorizeQuery,
    request: &'call AuthorizeRequest<'call>,
    server_name: Option<&'call str>,
    now: i64,
}

fn authorize_query(values: &QueryValues) -> AuthorizeQuery {
    AuthorizeQuery {
        redirect_uri: values.text("redirect_uri").unwrap_or_default().to_owned(),
        client_id: values.text("client_id").map(str::to_owned),
        state: values.text("state").unwrap_or_default().to_owned(),
        code_challenge: values.text("code_challenge").map(str::to_owned),
        code_challenge_method: values.text("code_challenge_method").map(str::to_owned),
        response_type: values.text("response_type").map(str::to_owned),
        scope: values.text("scope").map(str::to_owned),
        resource: values.text("resource").map(str::to_owned),
    }
}

pub(crate) async fn authorize_endpoint<
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
>(
    State(browser): State<
        Arc<OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>>,
    >,
    page: Option<Path<String>>,
    request: Request,
) -> Result<Response, OauthBrowserError> {
    let (parts, _body) = request.into_parts();
    let snapshot = reply::request_parts(&parts, &browser.trusted_network);
    let base_url = reply::request_base_url(&parts, &browser.trusted_network);
    let view = reply::request_view(&snapshot, &base_url);
    let values = QueryValues::read(&snapshot);
    values.require(&["redirect_uri"])?;
    let query = authorize_query(&values);
    let server_name = page.as_ref().map(|Path(name)| name.as_str());
    let request = AuthorizeRequest {
        client_id: query.client_id.as_deref().unwrap_or_default(),
        redirect_uri: &query.redirect_uri,
        state: &query.state,
        code_challenge: query.code_challenge.as_deref(),
        code_challenge_method: query.code_challenge_method.as_deref(),
        response_type: query.response_type.as_deref(),
    };
    let call = AuthorizeCall {
        parts: &snapshot,
        view: &view,
        query: &query,
        request: &request,
        server_name,
        now: browser.clock.now().timestamp(),
    };
    let gateway_client = server_name.is_none()
        && non_empty(query.client_id.as_deref()).is_some()
        && is_gateway_dcr_client_id(query.client_id.as_deref());
    if gateway_client {
        return Ok(dcr_authorize(&browser, &call).await);
    }
    server_authorize(&browser, &call).await
}

async fn dcr_authorize<
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    call: &AuthorizeCall<'_>,
) -> Response {
    let session_user_id = browser.sessions.session_user_id(call.parts).await;
    let resource = call.query.resource.as_deref();
    let answer = if is_proxy_api_resource(&call.view.base_url, resource) {
        let native = NativeClientAuthorize {
            view: call.view,
            request: call.request,
            session_user_id: session_user_id.as_deref(),
            now: call.now,
        };
        native_client_authorize(
            &native,
            &browser.consent_teams,
            browser.consent_page.as_ref(),
            &browser.cipher,
            browser.tokens.as_ref(),
        )
        .await
    } else {
        let aggregate = AggregateAuthorize {
            view: call.view,
            request: call.request,
            session_user_id: session_user_id.as_deref(),
            resource,
            now: call.now,
        };
        let servers = browser.registry.read().await;
        aggregate_authorize(
            &aggregate,
            &servers,
            &browser.cipher,
            browser.tokens.as_ref(),
        )
    };
    reply::gateway_response(answer)
}

async fn server_authorize<
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    call: &AuthorizeCall<'_>,
) -> Result<Response, OauthBrowserError> {
    let (server, client_id) = resolve_authorize_server(browser, call).await?;
    let reply_value = browser
        .flows
        .authorize_with_server(AuthorizeArgs {
            request: call.parts,
            server: &server,
            client_id: &client_id,
            redirect_uri: &call.query.redirect_uri,
            state: &call.query.state,
            code_challenge: call.query.code_challenge.as_deref(),
            code_challenge_method: call.query.code_challenge_method.as_deref(),
            response_type: call.query.response_type.as_deref(),
            scope: call.query.scope.as_deref(),
            ephemeral_dcr_client: None,
        })
        .await
        .map_err(|error| OauthBrowserError::Flow(Box::new(error)))?;
    Ok(reply::flow_response(reply_value))
}

async fn resolve_authorize_server<
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    call: &AuthorizeCall<'_>,
) -> Result<(MCPServer, String), OauthBrowserError> {
    let lookup = non_empty(call.server_name).or(non_empty(call.query.client_id.as_deref()));
    let client_ip = call.parts.client_ip.as_deref();
    let fallback = call.server_name.is_none();
    let Some(server) = find_server(&browser.registry, lookup, fallback, client_ip).await else {
        return Err(OauthBrowserError::Rejected {
            status: StatusCode::NOT_FOUND,
            detail: WireJson::Text(SERVER_NOT_FOUND.to_owned()),
        });
    };
    ensure_oauth2(&server).map_err(|rejection| OauthBrowserError::Rejected {
        status: StatusCode::BAD_REQUEST,
        detail: detail_object("server_not_oauth2", rejection.message),
    })?;
    let client_id = non_empty(server.fields.client_id.as_deref())
        .or(non_empty(call.query.client_id.as_deref()))
        .unwrap_or_default();
    if client_id.is_empty() {
        return Err(OauthBrowserError::Rejected {
            status: StatusCode::BAD_REQUEST,
            detail: WireJson::Object(IndexMap::from([(
                "error".to_owned(),
                WireJson::Text(CLIENT_ID_REQUIRED.to_owned()),
            )])),
        });
    }
    let resolved = client_id.to_owned();
    Ok((server, resolved))
}

pub(crate) async fn mcp_session_endpoint<
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
>(
    State(browser): State<
        Arc<OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>>,
    >,
    request: Request,
) -> Result<Response, OauthBrowserError> {
    let (parts, _body) = request.into_parts();
    let snapshot = reply::request_parts(&parts, &browser.trusted_network);
    let base_url = reply::request_base_url(&parts, &browser.trusted_network);
    let view = reply::request_view(&snapshot, &base_url);
    let values = QueryValues::read(&snapshot);
    values.require(&["redirect_uri", "client_id"])?;
    let query = authorize_query(&values);
    let request = AuthorizeRequest {
        client_id: query.client_id.as_deref().unwrap_or_default(),
        redirect_uri: &query.redirect_uri,
        state: &query.state,
        code_challenge: query.code_challenge.as_deref(),
        code_challenge_method: query.code_challenge_method.as_deref(),
        response_type: query.response_type.as_deref(),
    };
    let session_user_id = browser.sessions.session_user_id(&snapshot).await;
    let aggregate = AggregateAuthorize {
        view: &view,
        request: &request,
        session_user_id: session_user_id.as_deref(),
        resource: query.resource.as_deref(),
        now: browser.clock.now().timestamp(),
    };
    let answer = {
        let servers = browser.registry.read().await;
        aggregate_authorize(
            &aggregate,
            &servers,
            &browser.cipher,
            browser.tokens.as_ref(),
        )
    };
    Ok(reply::gateway_response(answer))
}

mod tests;
