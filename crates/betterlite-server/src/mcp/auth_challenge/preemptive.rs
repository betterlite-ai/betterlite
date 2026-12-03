mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use betterlite_auth::admitted_key::key_identity;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::client_auth_headers::{
    // ast-grep-ignore: no-long-names - B10155 exposes this LiteLLM helper name
    client_has_passthrough_authorization as has_passthrough_auth,
    // ast-grep-ignore: no-long-names - B10155 exposes this LiteLLM helper name
    client_has_per_server_auth_header as has_server_auth,
};
use betterlite_mcp::oauth_resource::challenge::{
    passthrough_metadata_url as metadata_url, passthrough_www_authenticate as www_authenticate,
    well_known_root_suffix,
};
use betterlite_mcp::server_oauth::flow::effective_oauth2_flow;
use betterlite_mcp::server_record::{MCPServer, OAuth2Flow};
use http::HeaderMap;
use secrecy::SecretString;

use super::{ChallengePorts, RequestScope, RequestView};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::routing::{authorization_header, forwarded_authorization};

pub struct PreemptiveInput<'request> {
    pub view: RequestView<'request>,
    pub scope: RequestScope<'request>,
    pub oauth2_headers: Option<&'request BTreeMap<String, SecretString>>,
    pub server_auth_headers: Option<&'request ServerAuthHeaders>,
    pub allowed_server_ids: Option<&'request BTreeSet<String>>,
    pub raw_headers: Option<&'request HeaderMap>,
}

#[must_use]
pub fn passthrough_metadata_url(view: &RequestView<'_>, server_name: &str) -> String {
    metadata_url(
        view.base_url,
        view.route_path,
        server_name,
        well_known_root_suffix(view.root_path),
    )
}

#[must_use]
pub fn passthrough_www_authenticate(
    view: &RequestView<'_>,
    server_name: &str,
    invalid_token: bool,
) -> String {
    let metadata = metadata_url(
        view.base_url,
        view.route_path,
        server_name,
        well_known_root_suffix(view.root_path),
    );
    www_authenticate(&metadata, invalid_token)
}

pub async fn preemptive_challenge<P: ChallengePorts>(
    ports: &P,
    input: &PreemptiveInput<'_>,
) -> Result<(), McpHttpError> {
    for name in input.scope.mcp_servers.unwrap_or_default() {
        let Some(found) = ports.server_by_name(name, input.scope.client_ip).await? else {
            continue;
        };
        if input
            .allowed_server_ids
            .is_some_and(|ids| !ids.contains(&found.fields.server_id))
        {
            continue;
        }
        if found.fields.auth_type == Some(MCPAuth::Oauth2)
            && found.fields.oauth2_flow == Some(OAuth2Flow::ClientCredentials)
        {
            continue;
        }
        let server = ports.ensure_discovered(found).await?;
        if server.fields.auth_type == Some(MCPAuth::Oauth2) {
            oauth2_challenge(ports, input, name, &server).await?;
            continue;
        }
        exchange_preflight(ports, input, &server).await?;
        forwarded_challenge(ports, input, name, &server).await?;
    }
    Ok(())
}

async fn oauth2_challenge<P: ChallengePorts>(
    ports: &P,
    input: &PreemptiveInput<'_>,
    name: &str,
    server: &MCPServer,
) -> Result<(), McpHttpError> {
    if effective_oauth2_flow(server) == Some(OAuth2Flow::ClientCredentials) {
        return Ok(());
    }
    if server.fields.delegate_auth_to_upstream {
        if input.oauth2_headers.is_some() {
            return Ok(());
        }
    } else {
        if ports.has_user_oauth_token(server, input.scope.auth).await? {
            return Ok(());
        }
        if !input
            .scope
            .auth
            .is_some_and(|auth| key_identity(auth).mcp_admitted_user_subject)
        {
            let challenge = authorization_uri(&input.view, name);
            return Err(McpHttpError {
                status: 401,
                detail: JsonValue::String("Unauthorized".to_owned()),
                headers: vec![("www-authenticate".to_owned(), challenge)],
            });
        }
    }
    Err(resource_challenge(&input.view, name, false))
}

async fn exchange_preflight<P: ChallengePorts>(
    ports: &P,
    input: &PreemptiveInput<'_>,
    server: &MCPServer,
) -> Result<(), McpHttpError> {
    if server.fields.auth_type == Some(MCPAuth::Oauth2TokenExchange)
        && input.oauth2_headers.is_none()
    {
        return Err(ports
            .token_exchange_challenge(server, input.view.root_path)
            .await);
    }
    if input.scope.mcp_servers.unwrap_or_default().len() == 1
        && ports
            .allowed_servers(&input.scope)
            .await?
            .iter()
            .any(|allowed| allowed.fields.server_id == server.fields.server_id)
    {
        ports
            .preflight_token_exchange(
                server,
                input.oauth2_headers,
                input.scope.auth,
                input.raw_headers,
            )
            .await?;
    }
    Ok(())
}

async fn forwarded_challenge<P: ChallengePorts>(
    ports: &P,
    input: &PreemptiveInput<'_>,
    name: &str,
    server: &MCPServer,
) -> Result<(), McpHttpError> {
    if server.is_oauth_passthrough()
        && !has_passthrough_auth(server, input.oauth2_headers, input.server_auth_headers)
    {
        return Err(resource_challenge(&input.view, name, false));
    }
    if input.scope.mcp_servers.unwrap_or_default().len() != 1
        || has_server_auth(server, input.server_auth_headers)
    {
        return Ok(());
    }
    if server.is_oauth_delegate() && forwarded_authorization(input.view.headers).is_none() {
        return Err(resource_challenge(&input.view, name, false));
    }
    if server.is_true_passthrough() && authorization_header(input.view.headers).is_none() {
        probe_true_passthrough(ports, &input.view, name, server).await?;
    }
    Ok(())
}

async fn probe_true_passthrough<P: ChallengePorts>(
    ports: &P,
    view: &RequestView<'_>,
    name: &str,
    server: &MCPServer,
) -> Result<(), McpHttpError> {
    if server.is_dcr_bridge() {
        return Err(resource_challenge(view, name, false));
    }
    let answer = ports
        .probe(
            server.fields.url.as_deref().unwrap_or_default(),
            &SecretString::from(""),
            Duration::from_secs(5),
        )
        .await;
    if answer.status == 401
        && let Some(challenge) = answer.www_authenticate
    {
        return Err(McpHttpError {
            status: 401,
            detail: JsonValue::String("Unauthorized".to_owned()),
            headers: vec![("www-authenticate".to_owned(), challenge)],
        });
    }
    Ok(())
}

fn authorization_uri(view: &RequestView<'_>, name: &str) -> String {
    let root = well_known_root_suffix(view.root_path);
    let tail = if view.route_path.starts_with(&format!("/mcp/{name}")) {
        format!("/mcp/{name}")
    } else {
        format!("/{name}")
    };
    format!(
        "Bearer authorization_uri=\"{}/.well-known/oauth-authorization-server{root}{tail}\"",
        view.base_url
    )
}

pub(super) fn resource_challenge(
    view: &RequestView<'_>,
    name: &str,
    invalid_token: bool,
) -> McpHttpError {
    let challenge = passthrough_www_authenticate(view, name, invalid_token);
    McpHttpError {
        status: 401,
        detail: JsonValue::String("Unauthorized".to_owned()),
        headers: vec![("www-authenticate".to_owned(), challenge)],
    }
}
