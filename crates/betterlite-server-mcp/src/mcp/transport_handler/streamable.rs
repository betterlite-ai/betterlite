mod flow;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use secrecy::SecretString;

use self::flow::Flow;
use super::errors::{Failure, failure_result, toolset_failure, version_refusal_response};
use super::shared::ChallengeInputs;
use super::shared::RequestFacts;
use super::shared::TOOLSET_ID_HEADER;
use super::shared::header_map;
use super::shared::run_challenges;
use super::shared::secret_headers;
use super::shared::secret_server_headers;
use super::shared::view_scope;
use super::{McpTransport, TransportPorts};
use crate::mcp::debug::auth_diagnostics::MCPAuthDiagnostics;
use crate::mcp::debug::headers::DebugServer;
use crate::mcp::debug::maybe_build_debug_headers;
use crate::mcp::request_admission::Admitted;
use crate::mcp::server_admin::shared::auth_text;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::gates::reject_disallowed_client;
use crate::mcp::transport_checks::gates::unsupported_protocol_version;
use crate::mcp::transport_checks::gates::version_refusal;
use crate::mcp::transport_checks::routing::servers_in_path;

pub(super) struct RequestInfo {
    pub(super) rewritten_path: String,
    pub(super) original_path: Option<String>,
    pub(super) proxy_mode: bool,
    pub(super) toolset_id: Option<String>,
    pub(super) client_ip: Option<String>,
    pub(super) facts: RequestFacts,
    pub(super) configured: Vec<SpecVersion>,
}

pub(super) struct Scoped {
    pub(super) server_list: Option<Vec<String>>,
    pub(super) single_server_endpoint: bool,
    pub(super) toolset_allowed: Option<BTreeSet<String>>,
}

struct Exchange {
    parts: Parts,
    body: Body,
    admitted: Admitted,
    info: RequestInfo,
}

pub(super) enum Prepared<'transport, Ports: TransportPorts> {
    Flow(Box<Flow<'transport, Ports>>, Body),
    Answer(Response<Body>),
}

// B8724's unsupported_protocol_version against B8190's configured versions, a refusal as the error
pub(super) fn checked_versions<Ports>(
    transport: &McpTransport<Ports>,
    headers: &HeaderMap,
) -> Result<Vec<SpecVersion>, Box<Response<Body>>>
where
    Ports: TransportPorts,
{
    let configured = transport.ports.configured_versions();
    let supported: Vec<String> = configured
        .iter()
        .map(|version| version.as_str().to_owned())
        .collect();
    unsupported_protocol_version(headers, &supported).map_or_else(
        || Ok(configured),
        |bad| {
            let refusal = version_refusal(&bad, &supported);
            Err(Box::new(version_refusal_response(&refusal)))
        },
    )
}

// steps 2 to 4 before the challenges: path servers, the allowlist, the stripped toolset header, the scope
pub(super) async fn prepare<Ports>(
    transport: &McpTransport<Ports>,
    mut parts: Parts,
    body: Body,
    admitted: Admitted,
    info: RequestInfo,
) -> Result<Prepared<'_, Ports>, McpHttpError>
where
    Ports: TransportPorts,
{
    let path_servers = servers_in_path(&info.rewritten_path);
    let single_server_endpoint = path_servers.as_ref().is_some_and(|names| names.len() == 1);
    let server_list = path_servers.or_else(|| admitted.mcp_servers.clone());
    let allowlist = transport.ports.client_allowlist();
    reject_disallowed_client(allowlist.as_ref(), &parts.headers, Some(&admitted.auth))?;
    parts.headers.remove(TOOLSET_ID_HEADER);
    let (auth, toolset_allowed) =
        match toolset(transport, admitted.auth.clone(), info.toolset_id.as_deref()).await {
            Ok(answer) => answer,
            Err(failure) => {
                let response = failure_result(
                    failure,
                    &info.facts.base_url,
                    info.original_path.as_deref(),
                    &info.rewritten_path,
                )?;
                return Ok(Prepared::Answer(response));
            }
        };
    let scoped = Scoped {
        server_list,
        single_server_endpoint,
        toolset_allowed,
    };
    let exchange = Exchange {
        parts,
        body,
        admitted,
        info,
    };
    finish(transport, exchange, auth, scoped).await
}

// steps 4 and 5 plus the Flow: the challenges, the debug headers and the diagnostics handle
async fn finish<Ports>(
    transport: &McpTransport<Ports>,
    exchange: Exchange,
    auth: UserAPIKeyAuth,
    scoped: Scoped,
) -> Result<Prepared<'_, Ports>, McpHttpError>
where
    Ports: TransportPorts,
{
    let Exchange {
        parts,
        body,
        admitted,
        info,
    } = exchange;
    let oauth2 = secret_headers(&admitted.oauth2_headers);
    let server_auth = secret_server_headers(&admitted.mcp_server_auth_headers);
    let raw = header_map(&admitted.raw_headers);
    let servers = scoped.server_list.as_deref();
    let client_ip = info.client_ip.as_deref();
    let view_scope = view_scope(&info.facts, &parts.headers, &auth, servers, client_ip);
    let oauth2_option = Some(&oauth2).filter(|headers| !headers.is_empty());
    let inputs = ChallengeInputs {
        view_scope,
        oauth2: oauth2_option,
        server_auth: Some(&server_auth),
        raw: Some(&raw),
        allowed: scoped.toolset_allowed.as_ref(),
    };
    run_challenges(&transport.ports, &inputs).await?;
    let debug_headers = debug_for(transport, &admitted, servers, oauth2_option, client_ip).await;
    let diagnostics = debug_headers
        .as_ref()
        .map(|_headers| Arc::new(Mutex::new(MCPAuthDiagnostics::default())));
    let flow = Flow {
        transport,
        parts,
        peek: Bytes::new(),
        info,
        auth,
        admitted,
        scoped,
        debug_headers,
        diagnostics,
    };
    Ok(Prepared::Flow(Box::new(flow), body))
}

// step 3's toolset scope: the auth B6593 resolves and the ids it allows, both only with a toolset id
async fn toolset<Ports>(
    transport: &McpTransport<Ports>,
    auth: UserAPIKeyAuth,
    toolset_id: Option<&str>,
) -> Result<(UserAPIKeyAuth, Option<BTreeSet<String>>), Failure>
where
    Ports: TransportPorts,
{
    let Some(id) = toolset_id else {
        return Ok((auth, None));
    };
    let scoped = transport
        .ports
        .apply_toolset_scope(&auth, id)
        .await
        .map_err(toolset_failure)?;
    let allowed = transport
        .ports
        .toolset_server_ids(id)
        .await
        .map_err(toolset_failure)?;
    Ok((scoped, Some(allowed)))
}

// step 5's B8194 debug headers: the first scoped server the registry knows, then the raw headers
async fn debug_for<Ports>(
    transport: &McpTransport<Ports>,
    admitted: &Admitted,
    servers: Option<&[String]>,
    oauth2: Option<&BTreeMap<String, SecretString>>,
    client_ip: Option<&str>,
) -> Option<Vec<(String, String)>>
where
    Ports: TransportPorts,
{
    let pairs: Vec<(&[u8], &[u8])> = admitted
        .raw_headers
        .iter()
        .map(|(name, value)| (name.as_bytes(), value.as_bytes()))
        .collect();
    let raw = RawHeaders::from_pairs(&pairs).ok()?;
    let mut url = None;
    let mut auth_type = None;
    for name in servers.unwrap_or_default() {
        let Ok(Some(server)) = transport.ports.server_by_name(name, client_ip).await else {
            continue;
        };
        url = server.fields.url;
        auth_type = server.fields.auth_type.map(auth_text);
        break;
    }
    let mut debug_servers = Vec::new();
    if url.is_some() || auth_type.is_some() {
        debug_servers.push(DebugServer {
            url: url.as_deref(),
            auth_type,
        });
    }
    maybe_build_debug_headers(Some(&raw), &debug_servers, oauth2)
}
