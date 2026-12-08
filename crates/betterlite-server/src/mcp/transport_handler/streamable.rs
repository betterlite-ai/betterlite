mod flow;
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Request, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use secrecy::SecretString;

use self::flow::Flow;
use super::AdmitRequest;
use super::McpTransport;
use super::TransportPorts;
use super::errors::Failure;
use super::errors::failure_result;
use super::errors::version_refusal_response;
use super::shared::ChallengeInputs;
use super::shared::TOOLSET_ID_HEADER;
use super::shared::header_map;
use super::shared::read_mcp_body;
use super::shared::run_challenges;
use super::shared::secret_headers;
use super::shared::secret_server_headers;
use super::shared::view_scope;
use crate::auth::body_buffering::max_body_bytes;
use crate::mcp::debug::auth_diagnostics::MCPAuthDiagnostics;
use crate::mcp::debug::headers::DebugServer;
use crate::mcp::debug::maybe_build_debug_headers;
use crate::mcp::request_admission::Admitted;
use crate::mcp::server_admin::shared::auth_text;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::gates::reject_disallowed_client;
use crate::mcp::transport_checks::gates::reject_disallowed_origin;
use crate::mcp::transport_checks::gates::unsupported_protocol_version;
use crate::mcp::transport_checks::gates::version_refusal;
use crate::mcp::transport_checks::peek::PEEK_LIMIT;
use crate::mcp::transport_checks::routing::servers_in_path;

pub(super) struct RequestInfo {
    pub(super) rewritten_path: String,
    pub(super) original_path: Option<String>,
    pub(super) proxy_mode: bool,
    pub(super) toolset_id: Option<String>,
    pub(super) client_ip: Option<String>,
    pub(super) facts: super::RequestFacts,
}

pub(super) struct Scoped {
    pub(super) server_list: Option<Vec<String>>,
    pub(super) scoped_server_endpoint: bool,
    pub(super) toolset_allowed: Option<BTreeSet<String>>,
}

struct Exchange {
    parts: Parts,
    bytes: Bytes,
    admitted: Admitted,
    info: RequestInfo,
}

pub(super) enum Prepared<'transport, Ports: TransportPorts> {
    Flow(Flow<'transport, Ports>),
    Answer(Response<Body>),
}

impl<Ports: TransportPorts> McpTransport<Ports> {
    pub async fn handle(
        &self,
        request: Request<Body>,
        rewritten_path: &str,
        original_path: Option<&str>,
        proxy_mode: bool,
        toolset_id: Option<String>,
    ) -> Result<Response<Body>, McpHttpError> {
        let limit = max_body_bytes(&request);
        let (parts, body) = request.into_parts();
        reject_disallowed_origin(&self.ports.cors_origins(), &parts.headers)?;
        let configured = match self.checked_versions(&parts.headers) {
            Ok(versions) => versions,
            Err(response) => return Ok(response),
        };
        let facts = self.ports.request_facts(&parts);
        let client_ip = self.ports.client_ip(&parts);
        let admitted = match self
            .ports
            .admit(AdmitRequest {
                parts: &parts,
                route: rewritten_path,
            })
            .await
        {
            Ok(admitted) => admitted,
            Err(failure) => {
                let base_url = &facts.base_url;
                return failure_result(failure, base_url, original_path, rewritten_path);
            }
        };
        let bytes = match read_mcp_body(&parts, body, limit).await {
            Ok(bytes) => bytes,
            Err(response) => return Ok(response),
        };
        let info = RequestInfo {
            rewritten_path: rewritten_path.to_owned(),
            original_path: original_path.map(str::to_owned),
            proxy_mode,
            toolset_id,
            client_ip,
            facts,
        };
        match self
            .prepare(parts, bytes, admitted, info, configured)
            .await?
        {
            Prepared::Flow(flow) => flow.serve().await,
            Prepared::Answer(response) => Ok(response),
        }
    }

    pub(super) fn checked_versions(
        &self,
        headers: &HeaderMap,
    ) -> Result<Vec<SpecVersion>, Response<Body>> {
        let configured = self.ports.configured_versions();
        let supported: Vec<String> = configured
            .iter()
            .map(|version| version.as_str().to_owned())
            .collect();
        match unsupported_protocol_version(headers, &supported) {
            Some(bad) => {
                let refusal = version_refusal(&bad, &supported);
                Err(version_refusal_response(&refusal))
            }
            None => Ok(configured),
        }
    }

    async fn prepare(
        &self,
        mut parts: Parts,
        bytes: Bytes,
        admitted: Admitted,
        info: RequestInfo,
        configured: Vec<SpecVersion>,
    ) -> Result<Prepared<'_, Ports>, McpHttpError> {
        let path_servers = servers_in_path(&info.rewritten_path);
        let scoped_server_endpoint = path_servers.as_ref().is_some_and(|names| names.len() == 1);
        let server_list = path_servers.or_else(|| admitted.mcp_servers.clone());
        let allowlist = self.ports.client_allowlist();
        reject_disallowed_client(allowlist.as_ref(), &parts.headers, Some(&admitted.auth))?;
        parts.headers.remove(TOOLSET_ID_HEADER);
        let toolset_id = info.toolset_id.as_deref();
        let (auth, toolset_allowed) = match self.toolset(admitted.auth.clone(), toolset_id).await {
            Ok(answer) => answer,
            Err(failure) => return self.answer_failure(failure, &info),
        };
        let scoped = Scoped {
            server_list,
            scoped_server_endpoint,
            toolset_allowed,
        };
        let exchange = Exchange {
            parts,
            bytes,
            admitted,
            info,
        };
        self.finish(exchange, auth, scoped, configured).await
    }

    async fn finish(
        &self,
        exchange: Exchange,
        auth: UserAPIKeyAuth,
        scoped: Scoped,
        configured: Vec<SpecVersion>,
    ) -> Result<Prepared<'_, Ports>, McpHttpError> {
        let Exchange {
            parts,
            bytes,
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
        run_challenges(&self.ports, &inputs).await?;
        let debug_headers = self
            .debug_for(&admitted, servers, oauth2_option, client_ip)
            .await;
        let diagnostics = debug_headers
            .as_ref()
            .map(|_headers| MCPAuthDiagnostics::default());
        let peek = bytes.slice(..bytes.len().min(PEEK_LIMIT));
        Ok(Prepared::Flow(Flow {
            transport: self,
            parts,
            bytes,
            peek,
            info,
            auth,
            admitted,
            scoped,
            debug_headers,
            diagnostics,
            configured,
        }))
    }

    fn answer_failure(
        &self,
        failure: Failure,
        info: &RequestInfo,
    ) -> Result<Prepared<'_, Ports>, McpHttpError> {
        let rewritten = &info.rewritten_path;
        match failure_result(
            failure,
            &info.facts.base_url,
            info.original_path.as_deref(),
            rewritten,
        ) {
            Ok(response) => Ok(Prepared::Answer(response)),
            Err(error) => Err(error),
        }
    }

    async fn toolset(
        &self,
        auth: UserAPIKeyAuth,
        toolset_id: Option<&str>,
    ) -> Result<(UserAPIKeyAuth, Option<BTreeSet<String>>), Failure> {
        let Some(toolset_id) = toolset_id else {
            return Ok((auth, None));
        };
        let scoped = self
            .ports
            .apply_toolset_scope(&auth, toolset_id)
            .await
            .map_err(super::errors::toolset_failure)?;
        let allowed = self
            .ports
            .toolset_server_ids(toolset_id)
            .await
            .map_err(super::errors::toolset_failure)?;
        Ok((scoped, Some(allowed)))
    }

    async fn debug_for(
        &self,
        admitted: &Admitted,
        servers: Option<&[String]>,
        oauth2: Option<&BTreeMap<String, SecretString>>,
        client_ip: Option<&str>,
    ) -> Option<Vec<(String, String)>> {
        let pairs: Vec<(&[u8], &[u8])> = admitted
            .raw_headers
            .iter()
            .map(|(name, value)| (name.as_bytes(), value.as_bytes()))
            .collect();
        let raw = RawHeaders::from_pairs(&pairs).ok()?;
        let mut url = None;
        let mut auth_type = None;
        for name in servers.unwrap_or_default() {
            let Ok(Some(server)) = self.ports.server_by_name(name, client_ip).await else {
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
}
