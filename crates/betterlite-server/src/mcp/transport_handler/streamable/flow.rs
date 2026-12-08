use std::mem;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::{Extensions, Method, Request, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::wire_compat::capabilities::policy::GatewayVersionPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use opentelemetry::Context;

use super::RequestInfo;
use super::Scoped;
use crate::mcp::auth_challenge::RequestScope;
use crate::mcp::auth_challenge::init_scope::{InitializeOptions, initialize_overrides};
use crate::mcp::auth_user::McpAuthFields;
use crate::mcp::debug::DebugSendHeaders;
use crate::mcp::debug::auth_diagnostics::MCPAuthDiagnostics;
use crate::mcp::gateway_server::GatewayServer;
use crate::mcp::gateway_server::init_options::InitOverrides;
use crate::mcp::message_tracing::MessageTrace;
use crate::mcp::modern_transport::takes_modern_path;
use crate::mcp::request_admission::Admitted;
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::session_registry::ClientInfo;
use crate::mcp::session_registry::SessionRegistry;
use crate::mcp::session_registry::stale::{StaleOutcome, StaleSessions as _};
use crate::mcp::session_registry::tracking::Registration;
use crate::mcp::session_registry::tracking::RequestGuard;
use crate::mcp::session_registry::tracking::Tracking as _;
use crate::mcp::stream_transport::wire;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::peek::{
    initialize_client_info, is_initialize_request, is_jsonrpc_response,
};
use crate::mcp::transport_checks::routing::{owner_fingerprint, session_id_header};
use crate::mcp::transport_handler::McpTransport;
use crate::mcp::transport_handler::TransportPorts;
use crate::mcp::transport_handler::errors;
use crate::mcp::transport_handler::shared::AuthInputs;
use crate::mcp::transport_handler::shared::apply_headers;
use crate::mcp::transport_handler::shared::auth_fields;

pub(super) struct Flow<'transport, Ports: TransportPorts> {
    pub(super) transport: &'transport McpTransport<Ports>,
    pub(super) parts: Parts,
    pub(super) bytes: Bytes,
    pub(super) peek: Bytes,
    pub(super) info: RequestInfo,
    pub(super) auth: UserAPIKeyAuth,
    pub(super) admitted: Admitted,
    pub(super) scoped: Scoped,
    pub(super) debug_headers: Option<Vec<(String, String)>>,
    pub(super) diagnostics: Option<MCPAuthDiagnostics>,
    pub(super) configured: Vec<SpecVersion>,
}

// handle_streamable_http_mcp after the checks: owner binding, the stale id, then the chosen manager
impl<Ports: TransportPorts> Flow<'_, Ports> {
    pub(super) async fn serve(mut self) -> Result<Response<Body>, McpHttpError> {
        let owner = self.owner();
        let mut session_id = session_id_header(&self.parts.headers);
        if let Some(id) = session_id.as_deref() {
            let bound = self.transport.registry.owner_of(id);
            if bound.is_some_and(|expected| expected != owner) {
                return Ok(self.answer(errors::owner_mismatch_response()));
            }
        }
        if let Some(id) = session_id.as_deref() {
            match self.transport.registry.check_stale(id, &self.parts.method) {
                StaleOutcome::Done(response) => return Ok(self.answer(response)),
                StaleOutcome::Continue => {}
                StaleOutcome::StripHeader => {
                    self.parts.headers.remove(wire::MCP_SESSION_ID_HEADER);
                    session_id = None;
                }
            }
        }
        let is_initialize = self.parts.method == Method::POST && is_initialize_request(&self.peek);
        if takes_modern_path(&self.parts.headers) {
            return self.serve_modern().await;
        }
        if is_initialize
            && session_id.is_none()
            && !self.transport.registry.enforce_owner_cap(&owner)
        {
            return Ok(self.answer(errors::session_cap_response()));
        }
        self.execute(session_id, &owner, is_initialize).await
    }

    async fn serve_modern(&self) -> Result<Response<Body>, McpHttpError> {
        let session_auth = SessionAuth::new(self.fields());
        let (instructions, server_name) = self.init_overrides(false).await?;
        let handler = self.gateway(session_auth, instructions, server_name);
        let response = self.transport.modern.handle(self.request(), handler).await;
        Ok(self.answer(response))
    }

    // the try block: the lock, the guard, the dispatch and the finally that releases the guard
    async fn execute(
        self,
        session_id: Option<String>,
        owner: &str,
        is_initialize: bool,
    ) -> Result<Response<Body>, McpHttpError> {
        let stateful = session_id.is_some() || is_initialize;
        let registry = Arc::clone(&self.transport.registry);
        let guard = match session_id.as_deref() {
            Some(id) if stateful => registry.begin_request(id),
            _ => RequestGuard::default(),
        };
        let mut finish = FinishGuard {
            registry: Arc::clone(&registry),
            guard,
            method_is_delete: self.parts.method == Method::DELETE,
        };
        let is_jsonrpc = self.parts.method == Method::POST && is_jsonrpc_response(&self.peek);
        let locked = stateful
            && session_id.is_some()
            && !is_jsonrpc
            && matches!(self.parts.method, Method::POST | Method::DELETE);
        let held = match session_id.as_deref() {
            Some(id) if locked => Some(registry.session_lock(id).lock_owned().await),
            _ => None,
        };
        let dispatched = self
            .dispatch(
                session_id.as_deref(),
                owner,
                is_initialize,
                &mut finish.guard,
            )
            .await;
        drop(held);
        drop(finish);
        Ok(self.answer(dispatched?))
    }

    // _dispatch: session auth, initialize scope, the gateway handler and the post-dispatch bookkeeping
    async fn dispatch(
        &self,
        session_id: Option<&str>,
        owner: &str,
        is_initialize: bool,
        guard: &mut RequestGuard,
    ) -> Result<Response<Body>, McpHttpError> {
        let stateful = session_id.is_some() || is_initialize;
        let existing = if stateful {
            session_id.and_then(|id| self.transport.registry.session_auth(id))
        } else {
            None
        };
        let session_auth =
            SessionAuth::set_or_update(existing.as_ref(), self.fields(), is_initialize);
        let touching = stateful && existing.is_some() && self.parts.method != Method::DELETE;
        if touching && let Some(id) = session_id {
            self.transport.registry.touch(id);
        }
        let (instructions, server_name) = self.init_overrides(is_initialize).await?;
        let handler = self.gateway(session_auth.clone(), instructions, server_name);
        let response = if stateful {
            self.transport
                .stateful
                .handle(self.request(), handler)
                .await
        } else {
            self.transport
                .stateless
                .handle(self.request(), handler)
                .await
        };
        if stateful
            && is_initialize
            && let Some(new_id) = session_id_header(response.headers())
        {
            let registration = Registration {
                auth: session_auth,
                owner: owner.to_owned(),
                client_info: client_info_from(&self.peek),
            };
            self.transport
                .registry
                .register(&new_id, registration, guard);
        }
        if stateful && self.parts.method == Method::DELETE {
            if let Some(id) = session_id {
                self.transport.registry.remove_tracking(id);
            }
        }
        Ok(response)
    }

    async fn init_overrides(
        &self,
        is_initialize: bool,
    ) -> Result<(Option<String>, Option<String>), McpHttpError> {
        let scope = RequestScope {
            auth: Some(&self.auth),
            mcp_servers: self.scoped.server_list.as_deref(),
            client_ip: self.info.client_ip.as_deref(),
        };
        let options = InitializeOptions {
            scoped_server_endpoint: self.scoped.scoped_server_endpoint,
            is_initialize,
        };
        initialize_overrides(&self.transport.ports, &scope, options).await
    }

    fn gateway(
        &self,
        session_auth: SessionAuth,
        instructions: Option<String>,
        server_name: Option<String>,
    ) -> GatewayServer<Ports::Operations> {
        let mut request_scope = Extensions::new();
        if let Some(diagnostics) = &self.diagnostics {
            request_scope.insert(diagnostics.clone());
        }
        let context = McpContext {
            request_scope,
            active_toolset_id: self.info.toolset_id.clone(),
            initialize_instructions: instructions.clone(),
            gateway_server_name: server_name.clone(),
            proxy_mode: self.info.proxy_mode,
        };
        let overrides = InitOverrides {
            instructions,
            server_name,
            proxy_mode: self.info.proxy_mode,
        };
        let server = GatewayServer::new(
            self.transport.ports.operations(),
            session_auth,
            overrides,
            context,
        );
        server.with_version_policy(GatewayVersionPolicy {
            versions: self.configured.clone(),
        })
    }

    fn request(&self) -> Request<Body> {
        let route = Some(self.info.facts.route_path.as_str());
        let trace = MessageTrace::capture(Some(&Context::current()), route, None);
        let body = Body::from(self.bytes.clone());
        let mut request = Request::from_parts(self.parts.clone(), body);
        request.extensions_mut().insert(trace);
        request
    }

    fn fields(&self) -> McpAuthFields {
        let inputs = AuthInputs {
            auth: &self.auth,
            mcp_auth_header: self.admitted.mcp_auth_header.as_deref(),
            servers: self.scoped.server_list.as_deref(),
            server_auth: &self.admitted.mcp_server_auth_headers,
            oauth2: &self.admitted.oauth2_headers,
            raw: &self.admitted.raw_headers,
            client_ip: self.info.client_ip.as_deref(),
        };
        auth_fields(&inputs)
    }

    fn owner(&self) -> String {
        let oauth2 = Some(&self.admitted.oauth2_headers);
        let client_ip = self.info.client_ip.as_deref();
        owner_fingerprint(Some(&self.auth), oauth2, client_ip)
    }

    // MCPDebug.wrap_send_with_debug_headers: appended whatever the status, diagnostics only for POST
    fn answer(&self, mut response: Response<Body>) -> Response<Body> {
        let Some(debug_headers) = self.debug_headers.as_ref() else {
            return response;
        };
        let diagnostics = if self.parts.method == Method::POST {
            self.diagnostics.as_ref()
        } else {
            None
        };
        let send = DebugSendHeaders {
            debug_headers: debug_headers.clone(),
            diagnostics,
        };
        apply_headers(&mut response, &send.headers());
        response
    }
}

fn client_info_from(bytes: &[u8]) -> Option<ClientInfo> {
    let wire_client = initialize_client_info(bytes)?;
    let client = ClientInfo {
        name: wire_client.name,
        version: wire_client.version,
    };
    Some(client)
}

// the finally block under task cancellation: dropping the future still decrements the counters
struct FinishGuard {
    registry: Arc<SessionRegistry>,
    guard: RequestGuard,
    method_is_delete: bool,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        let guard = mem::take(&mut self.guard);
        self.registry.finish(guard, self.method_is_delete);
    }
}
