use std::collections::{BTreeMap, BTreeSet};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use futures_util::FutureExt as _;
use secrecy::SecretString;

use crate::mcp::auth_challenge::preemptive::{PreemptiveInput, preemptive_challenge};
use crate::mcp::auth_challenge::probe::check_passthrough_auth;
use crate::mcp::auth_challenge::{ChallengePorts, RequestScope, RequestView};
use crate::mcp::auth_user::McpAuthFields;
use crate::mcp::request_admission::PerServerHeaders;
use crate::mcp::transport_checks::McpHttpError;

pub(super) const TOOLSET_ID_HEADER: &str = "x-mcp-toolset-id";

// get_request_base_url plus the two paths get_request_route and the ASGI scope report
pub struct RequestFacts {
    pub base_url: String,
    pub route_path: String,
    pub root_path: String,
    pub effective_root_path: String,
}

pub(super) struct AuthInputs<'request> {
    pub(super) auth: &'request UserAPIKeyAuth,
    pub(super) mcp_auth_header: Option<&'request str>,
    pub(super) servers: Option<&'request [String]>,
    pub(super) server_auth: &'request PerServerHeaders,
    pub(super) oauth2: &'request BTreeMap<String, String>,
    pub(super) raw: &'request [(String, String)],
    pub(super) client_ip: Option<&'request str>,
}

pub(super) fn auth_fields(input: &AuthInputs<'_>) -> McpAuthFields {
    let oauth2 = (!input.oauth2.is_empty()).then(|| secret_headers(input.oauth2));
    let raw_headers = input
        .raw
        .iter()
        .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
        .collect();
    McpAuthFields {
        user_api_key_auth: Some(input.auth.clone()),
        mcp_auth_header: input.mcp_auth_header.map(SecretString::from),
        mcp_servers: input.servers.map(<[String]>::to_vec),
        mcp_server_auth_headers: Some(secret_server_headers(input.server_auth)),
        oauth2_headers: oauth2,
        mcp_protocol_version: None,
        raw_headers: Some(raw_headers),
        client_ip: input.client_ip.map(str::to_owned),
    }
}

pub(super) fn secret_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, SecretString> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
        .collect()
}

pub(super) fn secret_server_headers(headers: &PerServerHeaders) -> ServerAuthHeaders {
    headers
        .iter()
        .map(|(name, values)| (name.clone(), secret_headers(values)))
        .collect()
}

#[derive(Clone, Copy)]
pub(super) struct ViewScope<'request> {
    pub(super) view: RequestView<'request>,
    pub(super) scope: RequestScope<'request>,
}

pub(super) fn view_scope<'request>(
    facts: &'request RequestFacts,
    headers: &'request HeaderMap,
    auth: &'request UserAPIKeyAuth,
    servers: Option<&'request [String]>,
    client_ip: Option<&'request str>,
) -> ViewScope<'request> {
    let view = RequestView {
        base_url: &facts.base_url,
        route_path: &facts.route_path,
        root_path: &facts.root_path,
        effective_root_path: &facts.effective_root_path,
        headers,
    };
    let scope = RequestScope {
        auth: Some(auth),
        mcp_servers: servers,
        client_ip,
    };
    ViewScope { view, scope }
}

pub(super) struct ChallengeInputs<'request> {
    pub(super) view_scope: ViewScope<'request>,
    pub(super) oauth2: Option<&'request BTreeMap<String, SecretString>>,
    pub(super) server_auth: Option<&'request ServerAuthHeaders>,
    pub(super) raw: Option<&'request HeaderMap>,
    pub(super) allowed: Option<&'request BTreeSet<String>>,
}

pub(super) async fn run_challenges<Ports>(
    ports: &Ports,
    inputs: &ChallengeInputs<'_>,
) -> Result<(), McpHttpError>
where
    Ports: ChallengePorts,
{
    // Both HTTP transports await these checks. Keep the ports' future types out of both handlers.
    preemptive_challenge(
        ports,
        &PreemptiveInput {
            view: inputs.view_scope.view,
            scope: inputs.view_scope.scope,
            oauth2_headers: inputs.oauth2,
            server_auth_headers: inputs.server_auth,
            allowed_server_ids: inputs.allowed,
            raw_headers: inputs.raw,
        },
    )
    .boxed()
    .await?;
    check_passthrough_auth(ports, &inputs.view_scope.view, &inputs.view_scope.scope)
        .boxed()
        .await
}

pub(super) fn header_map(pairs: &[(String, String)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let Ok(parsed_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(parsed_value) = HeaderValue::from_str(value) else {
            continue;
        };
        headers.append(parsed_name, parsed_value);
    }
    headers
}

pub(super) fn apply_headers(response: &mut Response<Body>, headers: &[(String, String)]) {
    for (name, value) in headers {
        let Ok(parsed_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(parsed_value) = HeaderValue::from_str(value) else {
            continue;
        };
        response.headers_mut().append(parsed_name, parsed_value);
    }
}
