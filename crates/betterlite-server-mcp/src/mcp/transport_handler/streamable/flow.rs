mod dispatch;

use std::sync::{Arc, Mutex, PoisonError};

use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::{Extensions, Method, Request, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::wire_compat::capabilities::policy::GatewayVersionPolicy;
use futures_util::stream::{self, StreamExt as _};
use opentelemetry::Context;

use super::{RequestInfo, Scoped};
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
use crate::mcp::session_registry::stale::{StaleOutcome, StaleSessions as _};
use crate::mcp::session_registry::tracking::Tracking as _;
use crate::mcp::stream_transport::wire;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::peek::is_initialize_request;
use crate::mcp::transport_checks::peek::peek_routing_body;
use crate::mcp::transport_checks::routing::owner_fingerprint;
use crate::mcp::transport_checks::routing::session_id_header;
use crate::mcp::transport_handler::errors;
use crate::mcp::transport_handler::shared::{AuthInputs, apply_headers, auth_fields};
use crate::mcp::transport_handler::{McpTransport, TransportPorts};

pub(in crate::mcp::transport_handler) struct Flow<'transport, Ports: TransportPorts> {
    pub(super) transport: &'transport McpTransport<Ports>,
    pub(super) parts: Parts,
    pub(super) peek: Bytes,
    pub(super) info: RequestInfo,
    pub(super) auth: UserAPIKeyAuth,
    pub(super) admitted: Admitted,
    pub(super) scoped: Scoped,
    pub(super) debug_headers: Option<Vec<(String, String)>>,
    pub(super) diagnostics: Option<Arc<Mutex<MCPAuthDiagnostics>>>,
}

// handle_streamable_http_mcp after the checks: owner binding, the stale id, then the chosen manager
impl<Ports: TransportPorts> Flow<'_, Ports> {
    pub(in crate::mcp::transport_handler) async fn serve(
        mut self,
        body: Body,
    ) -> Result<Response<Body>, McpHttpError> {
        let (owner, session_id) = match self.check_session().await {
            Ok(answer) => answer,
            Err(response) => return Ok(*response),
        };
        // _read_request_body_for_routing: only a POST is peeked, and the replayed body reaches the manager
        let replayed = if self.parts.method == Method::POST {
            let (replayed, peek) = peek_routing_body(body).await;
            self.peek = peek;
            replayed
        } else {
            body
        };
        let is_initialize = self.parts.method == Method::POST && is_initialize_request(&self.peek);
        if takes_modern_path(&self.parts.headers) {
            return self.serve_modern(replayed).await;
        }
        if is_initialize
            && session_id.is_none()
            && !self.transport.registry.enforce_owner_cap(&owner)
        {
            let refusal = errors::session_refusal_response(errors::SessionRefusal::OverCap);
            return Ok(self.answer(refusal).await);
        }
        dispatch::execute(dispatch::Execution {
            flow: self,
            session_id,
            owner,
            is_initialize,
            body: replayed,
        })
        .await
    }

    // step 6: the owner binding, then the stale id that is answered or stripped
    async fn check_session(&mut self) -> Result<(String, Option<String>), Box<Response<Body>>> {
        let owner = owner_fingerprint(
            Some(&self.auth),
            Some(&self.admitted.oauth2_headers),
            self.info.client_ip.as_deref(),
        );
        let mut session_id = session_id_header(&self.parts.headers);
        if let Some(id) = session_id.as_deref() {
            let bound = self.transport.registry.owner_of(id);
            if bound.is_some_and(|expected| expected != owner) {
                let refusal =
                    errors::session_refusal_response(errors::SessionRefusal::ForeignOwner);
                return Err(Box::new(self.answer(refusal).await));
            }
            match self.transport.registry.check_stale(id, &self.parts.method) {
                StaleOutcome::Done(response) => return Err(Box::new(self.answer(response).await)),
                StaleOutcome::Continue => {}
                StaleOutcome::StripHeader => {
                    self.parts.headers.remove(wire::MCP_SESSION_ID_HEADER);
                    session_id = None;
                }
            }
        }
        Ok((owner, session_id))
    }

    async fn serve_modern(&self, body: Body) -> Result<Response<Body>, McpHttpError> {
        let session_auth = SessionAuth::new(self.fields());
        let (instructions, server_name) = self.init_overrides(false).await?;
        let handler = self.gateway(session_auth, instructions, server_name);
        let response = self.transport.modern.handle(self.request(body), handler);
        Ok(self.answer(response.await).await)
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
            scoped_server_endpoint: self.scoped.single_server_endpoint,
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
            // the scope keeps the same handle the response renders, so a recording reaches both
            request_scope.insert(Arc::clone(diagnostics));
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
            versions: self.info.configured.clone(),
        })
    }

    fn request(&self, body: Body) -> Request<Body> {
        let route = Some(self.info.facts.route_path.as_str());
        let trace = MessageTrace::capture(Some(&Context::current()), route, None);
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

    // MCPDebug.wrap_send_with_debug_headers: a POST's start waits for the body's first frame, then reads what it recorded
    async fn answer(&self, mut response: Response<Body>) -> Response<Body> {
        let Some(debug_headers) = self.debug_headers.as_ref() else {
            return response;
        };
        if self.parts.method == Method::POST
            && let Some(shared) = self.diagnostics.as_ref()
        {
            let (parts, original) = response.into_parts();
            let mut frames = original.into_data_stream();
            let first = frames.next().await;
            let streamed = Body::from_stream(stream::iter(first).chain(frames));
            let mut held = Response::from_parts(parts, streamed);
            let headers = DebugSendHeaders {
                debug_headers: debug_headers.clone(),
                diagnostics: Some(&*shared.lock().unwrap_or_else(PoisonError::into_inner)),
            }
            .headers();
            apply_headers(&mut held, &headers);
            return held;
        }
        apply_headers(&mut response, debug_headers);
        response
    }
}
