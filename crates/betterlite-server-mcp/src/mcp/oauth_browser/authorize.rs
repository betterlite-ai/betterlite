use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_mcp::gateway_authorize::authorize::native::{
    NativeClientAuthorize, native_client_authorize,
};
use betterlite_mcp::gateway_authorize::authorize::{
    AggregateAuthorize, AuthorizeRequest, aggregate_authorize,
};
use betterlite_mcp::gateway_authorize::reply::RequestView;
use betterlite_mcp::gateway_authorize::scope::is_proxy_api_resource;
use betterlite_mcp::gateway_dcr::models::is_gateway_dcr_client_id;
use betterlite_mcp::gateway_dcr::ports::{LookupConsentTeams, LookupServerReachability};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json as WireJson;
use indexmap::IndexMap;

use super::ports::{CredentialRead, RedirectTrust, SessionReader};
use super::reply::{self, QueryValues, non_empty};
use super::{
    AUTHORIZE_MCP_SESSION_PATH, BrowserState, OauthBrowser, OauthBrowserError, detail_object,
    find_server,
};
use crate::mcp::oauth_routes::oauth2_gate::ensure_oauth2;
use crate::mcp::oauth_routes::ports::{AuthorizeArgs, OauthFlows, RequestParts};
use crate::mcp::oauth_routes::wire::{flow_reply_response, query_parameters};

const CLIENT_ID_REQUIRED: &str = "client_id is required but was not supplied and is not stored on the MCP server record. Provide client_id as a query parameter or configure it on the server.";
const SERVER_NOT_FOUND: &str = "MCP server not found";
const AUTHORIZE_REQUIRED: &[&str] = &["redirect_uri"];
const SESSION_REQUIRED: &[&str] = &["redirect_uri", "client_id"];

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
    session_route: bool,
    gateway_client: bool,
    now: i64,
}

// FastAPI binds mcp_server_name from the query on the root route; a path name wins over it
fn route_server_name<'name>(
    page_name: Option<&'name str>,
    values: &'name QueryValues,
    session_route: bool,
) -> Option<&'name str> {
    if session_route {
        return page_name;
    }
    page_name.or_else(|| values.text("mcp_server_name"))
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

// one handler for /authorize, /{mcp_server_name}/authorize and /authorize/mcp-session
pub(crate) async fn authorize_endpoint<
    Flows,
    Guard,
    Teams,
    Reach,
    Sessions,
    Redirects,
    Credentials,
>(
    State(browser): BrowserState<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    page: Option<Path<String>>,
    request: Request,
) -> Result<Response, OauthBrowserError>
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    let (parts, _body) = request.into_parts();
    let context = reply::request_context(&parts, &browser.trusted_network);
    let session_route = context
        .snapshot
        .uri
        .path()
        .ends_with(AUTHORIZE_MCP_SESSION_PATH);
    let values = QueryValues::from(query_parameters(context.snapshot.uri.query()));
    values.require(if session_route {
        SESSION_REQUIRED
    } else {
        AUTHORIZE_REQUIRED
    })?;
    let query = authorize_query(&values);
    let page_name = page.as_ref().map(|Path(name)| name.as_str());
    let server_name = route_server_name(page_name, &values, session_route);
    // the prefix check is false for an empty id, which is LiteLLM's client_id truthiness
    let gateway_client = server_name.is_none()
        && !session_route
        && is_gateway_dcr_client_id(query.client_id.as_deref());
    let authorize_request = AuthorizeRequest {
        client_id: query.client_id.as_deref().unwrap_or_default(),
        redirect_uri: &query.redirect_uri,
        state: &query.state,
        code_challenge: query.code_challenge.as_deref(),
        code_challenge_method: query.code_challenge_method.as_deref(),
        response_type: query.response_type.as_deref(),
    };
    let call = AuthorizeCall {
        parts: &context.snapshot,
        view: &context.view,
        query: &query,
        request: &authorize_request,
        server_name,
        session_route,
        gateway_client,
        now: browser.clock.now().timestamp(),
    };
    authorize_answer(&browser, &call).await
}

async fn authorize_answer<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    call: &AuthorizeCall<'_>,
) -> Result<Response, OauthBrowserError>
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    if !call.session_route && !call.gateway_client {
        return server_answer(&browser.flows, &browser.registry, call).await;
    }
    let session_user_id = browser.sessions.session_user_id(call.parts).await;
    let resource = call.query.resource.as_deref();
    // a proxy-API resource is the native client's consent page; every other gateway client takes the connect page
    let gateway_reply =
        if call.session_route || !is_proxy_api_resource(&call.view.base_url, resource) {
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
        } else {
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
        };
    Ok(reply::gateway_response(gateway_reply))
}

async fn server_answer<Flows>(
    flows: &Flows,
    registry: &SharedRegistry,
    call: &AuthorizeCall<'_>,
) -> Result<Response, OauthBrowserError>
where
    Flows: OauthFlows,
{
    let (server, client_id) = resolve_authorize_server(registry, call).await?;
    let reply_value = flows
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
    Ok(flow_reply_response(reply_value))
}

async fn resolve_authorize_server(
    registry: &SharedRegistry,
    call: &AuthorizeCall<'_>,
) -> Result<(MCPServer, String), OauthBrowserError> {
    let lookup = non_empty(call.server_name).or_else(|| non_empty(call.query.client_id.as_deref()));
    let client_ip = call.parts.client_ip.as_deref();
    let fallback = call.server_name.is_none();
    let Some(server) = find_server(registry, lookup, fallback, client_ip).await else {
        return Err(OauthBrowserError::Rejected {
            status: StatusCode::NOT_FOUND,
            detail: WireJson::Text(SERVER_NOT_FOUND.to_owned()),
        });
    };
    ensure_oauth2(&server).map_err(|rejection| OauthBrowserError::Rejected {
        status: StatusCode::BAD_REQUEST,
        detail: detail_object("server_not_oauth2", rejection.message),
    })?;
    let chosen_client_id = non_empty(server.fields.client_id.as_deref())
        .or_else(|| non_empty(call.query.client_id.as_deref()))
        .unwrap_or_default();
    if chosen_client_id.is_empty() {
        return Err(OauthBrowserError::Rejected {
            status: StatusCode::BAD_REQUEST,
            detail: WireJson::Object(IndexMap::from([(
                "error".to_owned(),
                WireJson::Text(CLIENT_ID_REQUIRED.to_owned()),
            )])),
        });
    }
    let resolved = chosen_client_id.to_owned();
    Ok((server, resolved))
}

mod tests;
