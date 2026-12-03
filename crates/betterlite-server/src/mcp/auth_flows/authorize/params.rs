use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod;
use betterlite_db::mcp_stored_contracts::secret::StoredSecret;
use betterlite_http::user_url::split::urlparse;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointAuthMethod;
use betterlite_mcp::oauth_resource::python_url;
use betterlite_mcp::oauth_resource::resource_identity::{
    UpstreamServer, resolve_upstream_resource,
};
use betterlite_mcp::oauth_state::query::append_query_params;
use betterlite_mcp::oauth_state::state::OauthState;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::{authorization_url, enforce_mode, redirect_reply};
use crate::mcp::oauth_routes::ports::{AuthorizeArgs, FlowError, FlowReply};

// _redirect_to_upstream_authorize (L832-L860): the client's own registration holds the binding.
pub(super) fn relay_redirect(
    server: &MCPServer,
    args: &AuthorizeArgs<'_>,
    code_challenge: &str,
    code_challenge_method: &str,
) -> Result<FlowReply, FlowError> {
    let upstream_url = authorization_url(server)?;
    let response_type = args
        .response_type
        .filter(|value| !value.is_empty())
        .unwrap_or("code");
    let mut params = Vec::new();
    params.push(("client_id".to_owned(), args.client_id.to_owned()));
    params.push(("redirect_uri".to_owned(), args.redirect_uri.to_owned()));
    params.push(("state".to_owned(), args.state.to_owned()));
    params.push(("response_type".to_owned(), response_type.to_owned()));
    params.push(("code_challenge".to_owned(), code_challenge.to_owned()));
    params.push((
        "code_challenge_method".to_owned(),
        code_challenge_method.to_owned(),
    ));
    if let Some(scope) = given_or_server_scope(server, args.scope) {
        params.push(("scope".to_owned(), scope));
    }
    if let Some(resource) = upstream_resource(server) {
        params.push(("resource".to_owned(), resource));
    }
    let location = merged_url(upstream_url, &params)?;
    redirect_reply(&location, StatusCode::TEMPORARY_REDIRECT, None)
}

// The state carries the user and the ephemeral client only when one of them exists.
pub(super) fn sealed_state(
    server: &MCPServer,
    args: &AuthorizeArgs<'_>,
    base_url: &str,
    litellm_user_id: Option<&str>,
    nonce: Option<&str>,
) -> OauthState {
    let ephemeral = args.ephemeral_dcr_client;
    let mcp_server_id =
        (litellm_user_id.is_some() || ephemeral.is_some()).then(|| server.fields.server_id.clone());
    OauthState {
        base_url: base_url.to_owned(),
        client_redirect_uri: Some(args.redirect_uri.to_owned()),
        code_challenge: args.code_challenge.map(str::to_owned),
        code_challenge_method: args.code_challenge_method.map(str::to_owned),
        dcr_client_id: ephemeral.map(|client| client.client_id.clone()),
        dcr_client_secret: ephemeral
            .and_then(|client| client.client_secret.as_ref())
            .map(|secret| StoredSecret(secret.clone())),
        dcr_token_endpoint_auth_method: ephemeral
            .and_then(|client| client.token_endpoint_auth_method)
            .map(stored_auth_method),
        litellm_user_id: litellm_user_id.map(str::to_owned),
        mcp_server_id,
        oauth_nonce: nonce.map(str::to_owned),
        original_state: args.state.to_owned(),
    }
}

const fn stored_auth_method(method: TokenEndpointAuthMethod) -> MCPTokenEndpointAuthMethod {
    match method {
        TokenEndpointAuthMethod::ClientSecretBasic => MCPTokenEndpointAuthMethod::ClientSecretBasic,
        TokenEndpointAuthMethod::ClientSecretPost => MCPTokenEndpointAuthMethod::ClientSecretPost,
    }
}

// The callback arm's upstream query, in LiteLLM's insertion order.
pub(super) fn authorize_params(
    server: &MCPServer,
    args: &AuthorizeArgs<'_>,
    nonce: Option<&str>,
    relay_state: &str,
    request_base_url: &str,
) -> Vec<(String, String)> {
    let mut params = Vec::new();
    push_client_params(server, args, relay_state, request_base_url, &mut params);
    if let Some(nonce) = nonce {
        params.push(("nonce".to_owned(), nonce.to_owned()));
    }
    if let Some(scope) = authorize_scope(server, args, enforce_mode(server)) {
        params.push(("scope".to_owned(), scope));
    }
    if let Some(challenge) = args.code_challenge.filter(|value| !value.is_empty()) {
        params.push(("code_challenge".to_owned(), challenge.to_owned()));
    }
    if let Some(method) = args.code_challenge_method.filter(|value| !value.is_empty()) {
        params.push(("code_challenge_method".to_owned(), method.to_owned()));
    }
    if let Some(resource) = upstream_resource(server) {
        params.push(("resource".to_owned(), resource));
    }
    params
}

fn push_client_params(
    server: &MCPServer,
    args: &AuthorizeArgs<'_>,
    relay_state: &str,
    request_base_url: &str,
    params: &mut Vec<(String, String)>,
) {
    let client_id = server
        .fields
        .client_id
        .as_deref()
        .filter(|client_id| !client_id.is_empty())
        .unwrap_or(args.client_id);
    let response_type = args
        .response_type
        .filter(|value| !value.is_empty())
        .unwrap_or("code");
    params.push(("client_id".to_owned(), client_id.to_owned()));
    params.push((
        "redirect_uri".to_owned(),
        format!("{request_base_url}/callback"),
    ));
    params.push(("state".to_owned(), relay_state.to_owned()));
    params.push(("response_type".to_owned(), response_type.to_owned()));
}

// Enforce binding needs an ID token, so openid joins any scope the client or server asked for.
fn authorize_scope(
    server: &MCPServer,
    args: &AuthorizeArgs<'_>,
    enforce_binding: bool,
) -> Option<String> {
    let mut scope = given_or_server_scope(server, args.scope);
    if !enforce_binding {
        return scope;
    }
    let words = scope.as_deref().unwrap_or_default();
    if !words.split_whitespace().any(|word| word == "openid") {
        scope = Some(format!("openid {words}").trim().to_owned());
    }
    scope
}

fn given_or_server_scope(server: &MCPServer, given: Option<&str>) -> Option<String> {
    if let Some(scope) = given.filter(|value| !value.is_empty()) {
        return Some(scope.to_owned());
    }
    let scopes = server
        .fields
        .scopes
        .as_ref()
        .filter(|values| !values.is_empty())?;
    Some(scopes.join(" "))
}

fn upstream_resource(server: &MCPServer) -> Option<String> {
    let target = UpstreamServer {
        upstream_resource: server.fields.upstream_resource.as_deref(),
        url: server.fields.url.as_deref(),
        server_id: &server.fields.server_id,
    };
    resolve_upstream_resource(&target)
}

// urlunparse(parsed._replace(query="")): the fragment stays, the query goes.
pub(super) fn base_url_without_query(redirect_uri: &str) -> String {
    let (before_fragment, fragment) = match redirect_uri.split_once('#') {
        Some((head, tail)) => (head, format!("#{tail}")),
        None => (redirect_uri, String::new()),
    };
    if let Some((head, _query)) = before_fragment.split_once('?') {
        return format!("{head}{fragment}");
    }
    format!("{before_fragment}{fragment}")
}

// The query pairs merge as Python's dicts do: a new key wins, keeps its first position, blank values drop.
pub(super) fn merged_url(url: &str, params: &[(String, String)]) -> Result<String, FlowError> {
    let parsed = urlparse(url, "").map_err(|_error| FlowError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: Json::Text("the gateway could not read the OAuth redirect URL".to_owned()),
    })?;
    let path = if parsed.params.is_empty() {
        parsed.path
    } else {
        format!("{};{}", parsed.path, parsed.params)
    };
    let mut merged = IndexMap::new();
    for (key, value) in form_urlencoded::parse(parsed.query.as_bytes()) {
        if !value.is_empty() {
            merged.insert(key.into_owned(), value.into_owned());
        }
    }
    for (key, value) in params {
        merged.insert(key.clone(), value.clone());
    }
    let pairs: Vec<(String, String)> = merged.into_iter().collect();
    let base = python_url::join(&parsed.scheme, &parsed.netloc, &path, "", &parsed.fragment);
    Ok(append_query_params(&base, &pairs))
}
