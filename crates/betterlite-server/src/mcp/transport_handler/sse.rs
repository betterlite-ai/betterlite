mod tests;

use axum::body::Body;
use axum::http::Extensions;
use axum::http::Method;
use axum::http::Request;
use axum::http::Response;
use axum::http::request::Parts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::wire_compat::capabilities::policy::GatewayVersionPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;

use super::AdmitRequest;
use super::McpTransport;
use super::RequestFacts;
use super::TransportPorts;
use super::errors::failure_result;
use super::shared::AuthInputs;
use super::shared::ChallengeInputs;
use super::shared::TOOLSET_ID_HEADER;
use super::shared::auth_fields;
use super::shared::header_map;
use super::shared::run_challenges;
use super::shared::secret_headers;
use super::shared::secret_server_headers;
use super::shared::view_scope;
use crate::mcp::auth_challenge::RequestScope;
use crate::mcp::auth_challenge::init_scope::InitializeOptions;
use crate::mcp::auth_challenge::init_scope::initialize_overrides;
use crate::mcp::gateway_server::GatewayServer;
use crate::mcp::gateway_server::init_options::InitOverrides;
use crate::mcp::request_admission::Admitted;
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::gates::reject_disallowed_client;
use crate::mcp::transport_checks::gates::reject_disallowed_origin;
use crate::mcp::transport_checks::routing::owner_fingerprint;
use crate::mcp::transport_checks::routing::servers_in_path;

// the request once the gates passed: what the challenges, the fields and the transport read
struct SseRequest {
    parts: Parts,
    body: Body,
    facts: RequestFacts,
    client_ip: Option<String>,
    admitted: Admitted,
}

struct SseScope {
    auth: UserAPIKeyAuth,
    servers: Option<Vec<String>>,
    scoped_server_endpoint: bool,
    client_ip: Option<String>,
}

// set_auth_context plus the owner fingerprint the legacy transport binds each session to
struct SseSession {
    scope: SseScope,
    auth: SessionAuth,
    owner: String,
}

impl<Ports: TransportPorts> McpTransport<Ports> {
    // handle_sse_mcp: the streamable gates and challenges, then the legacy SSE transport
    pub async fn handle_sse(&self, request: Request<Body>) -> Result<Response<Body>, McpHttpError> {
        let (parts, body) = request.into_parts();
        let cors = self.ports.cors_origins();
        reject_disallowed_origin(&cors, &parts.headers)?;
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
                route: &facts.route_path,
            })
            .await
        {
            Ok(admitted) => admitted,
            Err(failure) => {
                let original = parts.uri.path().to_owned();
                return failure_result(
                    failure,
                    &facts.base_url,
                    Some(&original),
                    &facts.route_path,
                );
            }
        };
        let request = SseRequest {
            parts,
            body,
            facts,
            client_ip,
            admitted,
        };
        self.serve_sse(request, configured).await
    }

    async fn serve_sse(
        &self,
        request: SseRequest,
        configured: Vec<SpecVersion>,
    ) -> Result<Response<Body>, McpHttpError> {
        let SseRequest {
            mut parts,
            body,
            facts,
            client_ip,
            admitted,
        } = request;
        let scope = sse_scope(&admitted, &facts, client_ip);
        let allowlist = self.ports.client_allowlist();
        reject_disallowed_client(allowlist.as_ref(), &parts.headers, Some(&scope.auth))?;
        parts.headers.remove(TOOLSET_ID_HEADER);
        self.challenge_sse(&parts, &facts, &admitted, &scope)
            .await?;
        let session = SseSession {
            auth: SessionAuth::new(auth_fields(&sse_auth_inputs(&admitted, &scope))),
            owner: sse_owner(&admitted, &scope),
            scope,
        };
        if parts.method == Method::POST {
            let query = parts.uri.query();
            let response = self
                .sse
                .post(query, &parts.headers, &session.owner, body)
                .await;
            return Ok(response);
        }
        self.connect_sse(&facts, session, configured).await
    }

    // _raise_preemptive_401_for_unauthenticated_servers then _check_passthrough_upstream_auth
    async fn challenge_sse(
        &self,
        parts: &Parts,
        facts: &RequestFacts,
        admitted: &Admitted,
        scope: &SseScope,
    ) -> Result<(), McpHttpError> {
        let oauth2 = secret_headers(&admitted.oauth2_headers);
        let server_auth = secret_server_headers(&admitted.mcp_server_auth_headers);
        let raw = header_map(&admitted.raw_headers);
        let view = view_scope(
            facts,
            &parts.headers,
            &scope.auth,
            scope.servers.as_deref(),
            scope.client_ip.as_deref(),
        );
        let inputs = ChallengeInputs {
            view_scope: view,
            oauth2: Some(&oauth2).filter(|headers| !headers.is_empty()),
            server_auth: Some(&server_auth),
            raw: Some(&raw),
            allowed: None,
        };
        run_challenges(&self.ports, &inputs).await
    }

    // GET: the gateway initialize scope wraps a fresh SSE stream for this caller
    async fn connect_sse(
        &self,
        facts: &RequestFacts,
        session: SseSession,
        configured: Vec<SpecVersion>,
    ) -> Result<Response<Body>, McpHttpError> {
        let request_scope = RequestScope {
            auth: Some(&session.scope.auth),
            mcp_servers: session.scope.servers.as_deref(),
            client_ip: session.scope.client_ip.as_deref(),
        };
        let options = InitializeOptions {
            scoped_server_endpoint: session.scope.scoped_server_endpoint,
            is_initialize: true,
        };
        let (instructions, server_name) =
            initialize_overrides(&self.ports, &request_scope, options).await?;
        let handler = sse_gateway(
            self.ports.operations(),
            session.auth,
            instructions,
            server_name,
            configured,
        );
        Ok(self.sse.connect(&facts.root_path, &session.owner, handler))
    }
}

fn sse_scope(admitted: &Admitted, facts: &RequestFacts, client_ip: Option<String>) -> SseScope {
    let path_servers = servers_in_path(&facts.route_path);
    let scoped_server_endpoint = path_servers.as_ref().is_some_and(|names| names.len() == 1);
    let servers = path_servers.or_else(|| admitted.mcp_servers.clone());
    SseScope {
        auth: admitted.auth.clone(),
        servers,
        scoped_server_endpoint,
        client_ip,
    }
}

fn sse_auth_inputs<'request>(
    admitted: &'request Admitted,
    scope: &'request SseScope,
) -> AuthInputs<'request> {
    AuthInputs {
        auth: &scope.auth,
        mcp_auth_header: admitted.mcp_auth_header.as_deref(),
        servers: scope.servers.as_deref(),
        server_auth: &admitted.mcp_server_auth_headers,
        oauth2: &admitted.oauth2_headers,
        raw: &admitted.raw_headers,
        client_ip: scope.client_ip.as_deref(),
    }
}

fn sse_owner(admitted: &Admitted, scope: &SseScope) -> String {
    let oauth2 = Some(&admitted.oauth2_headers);
    owner_fingerprint(Some(&scope.auth), oauth2, scope.client_ip.as_deref())
}

// the Server's own identity for the legacy transport, built around one SessionAuth
fn sse_gateway<Operations>(
    operations: Operations,
    session_auth: SessionAuth,
    instructions: Option<String>,
    server_name: Option<String>,
    configured: Vec<SpecVersion>,
) -> GatewayServer<Operations> {
    let context = McpContext {
        request_scope: Extensions::new(),
        active_toolset_id: None,
        initialize_instructions: instructions.clone(),
        gateway_server_name: server_name.clone(),
        proxy_mode: false,
    };
    let init = InitOverrides {
        instructions,
        server_name,
        proxy_mode: false,
    };
    let gateway = GatewayServer::new(operations, session_auth, init, context);
    gateway.with_version_policy(GatewayVersionPolicy {
        versions: configured,
    })
}
