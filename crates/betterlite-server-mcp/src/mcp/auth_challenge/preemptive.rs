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

use super::probe::ProbeAnswer;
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

impl PreemptiveInput<'_> {
    fn needs_auth_check(&self, server: &MCPServer) -> bool {
        if self
            .allowed_server_ids
            .is_some_and(|ids| !ids.contains(&server.fields.server_id))
        {
            return false;
        }
        server.fields.auth_type != Some(MCPAuth::Oauth2)
            || server.fields.oauth2_flow != Some(OAuth2Flow::ClientCredentials)
    }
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

pub async fn preemptive_challenge<P>(
    ports: &P,
    input: &PreemptiveInput<'_>,
) -> Result<(), McpHttpError>
where
    P: ChallengePorts,
{
    for name in input.scope.mcp_servers.unwrap_or_default() {
        let Some(found) = ports.server_by_name(name, input.scope.client_ip).await? else {
            continue;
        };
        if !input.needs_auth_check(&found) {
            continue;
        }
        let server = ports.ensure_discovered(found).await?;
        let challenge = match auth_step(input, &server) {
            AuthStep::Admit => None,
            AuthStep::Challenge(challenge) => Some(challenge),
            AuthStep::UserToken(challenge) => (!ports
                .has_user_oauth_token(&server, input.scope.auth)
                .await?)
                .then_some(challenge),
            AuthStep::Exchange => {
                exchange_preflight(ports, input, &server).await?;
                forwarded_challenge(ports, input, &server).await
            }
        };
        if let Some(refusal) = challenge {
            return Err(refusal.into_http(&input.view, name));
        }
    }
    Ok(())
}

enum AuthStep {
    Admit,
    Challenge(Challenge),
    UserToken(Challenge),
    Exchange,
}

fn auth_step(input: &PreemptiveInput<'_>, server: &MCPServer) -> AuthStep {
    if server.fields.auth_type != Some(MCPAuth::Oauth2) {
        return AuthStep::Exchange;
    }
    match (
        effective_oauth2_flow(server),
        server.fields.delegate_auth_to_upstream,
    ) {
        (Some(OAuth2Flow::ClientCredentials), _) => AuthStep::Admit,
        (Some(OAuth2Flow::AuthorizationCode) | None, true) => match input.oauth2_headers {
            Some(_) => AuthStep::Admit,
            None => AuthStep::Challenge(Challenge::Resource {
                invalid_token: false,
            }),
        },
        (Some(OAuth2Flow::AuthorizationCode) | None, false) => {
            let admitted = input
                .scope
                .auth
                .is_some_and(|auth| key_identity(auth).mcp_admitted_user_subject);
            AuthStep::UserToken(if admitted {
                Challenge::Resource {
                    invalid_token: false,
                }
            } else {
                Challenge::AuthorizationServer
            })
        }
    }
}

async fn exchange_preflight<P>(
    ports: &P,
    input: &PreemptiveInput<'_>,
    server: &MCPServer,
) -> Result<(), McpHttpError>
where
    P: ChallengePorts,
{
    if server.fields.auth_type == Some(MCPAuth::Oauth2TokenExchange)
        && input.oauth2_headers.is_none()
    {
        return Err(ports
            .token_exchange_challenge(server, input.view.root_path)
            .await);
    }
    if input.scope.mcp_servers.unwrap_or_default().len() != 1 {
        return Ok(());
    }
    let allowed = ports.allowed_servers(&input.scope).await?;
    if allowed
        .iter()
        .all(|candidate| candidate.fields.server_id != server.fields.server_id)
    {
        return Ok(());
    }
    ports
        .preflight_token_exchange(
            server,
            input.oauth2_headers,
            input.scope.auth,
            input.raw_headers,
        )
        .await
}

async fn forwarded_challenge<P>(
    ports: &P,
    input: &PreemptiveInput<'_>,
    server: &MCPServer,
) -> Option<Challenge>
where
    P: ChallengePorts,
{
    if server.is_oauth_passthrough()
        && !has_passthrough_auth(server, input.oauth2_headers, input.server_auth_headers)
    {
        return Some(Challenge::Resource {
            invalid_token: false,
        });
    }
    if input.scope.mcp_servers.unwrap_or_default().len() != 1
        || has_server_auth(server, input.server_auth_headers)
    {
        return None;
    }
    if server.is_oauth_delegate() && forwarded_authorization(input.view.headers).is_none() {
        return Some(Challenge::Resource {
            invalid_token: false,
        });
    }
    if server.is_true_passthrough() && authorization_header(input.view.headers).is_none() {
        return probe_true_passthrough(ports, server).await;
    }
    None
}

async fn probe_true_passthrough<P>(ports: &P, server: &MCPServer) -> Option<Challenge>
where
    P: ChallengePorts,
{
    if server.is_dcr_bridge() {
        return Some(Challenge::Resource {
            invalid_token: false,
        });
    }
    match ports
        .probe(
            server.fields.url.as_deref().unwrap_or_default(),
            &SecretString::from(""),
            Duration::from_secs(5),
        )
        .await
    {
        ProbeAnswer {
            status: 401,
            www_authenticate: Some(challenge),
        } => Some(Challenge::Upstream(challenge)),
        ProbeAnswer { .. } => None,
    }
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

pub(super) enum Challenge {
    Resource { invalid_token: bool },
    AuthorizationServer,
    Upstream(String),
}

impl Challenge {
    pub(super) fn into_http(self, view: &RequestView<'_>, name: &str) -> McpHttpError {
        let header = match self {
            Self::Resource { invalid_token } => {
                passthrough_www_authenticate(view, name, invalid_token)
            }
            Self::AuthorizationServer => authorization_uri(view, name),
            Self::Upstream(header) => header,
        };
        McpHttpError {
            status: 401,
            detail: JsonValue::String("Unauthorized".to_owned()),
            headers: vec![("www-authenticate".to_owned(), header)],
        }
    }
}
