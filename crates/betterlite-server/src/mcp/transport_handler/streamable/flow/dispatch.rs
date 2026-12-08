use std::mem;
use std::sync::Arc;

use axum::body::{Body, Response};
use axum::http::Method;

use super::Flow;
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::session_registry::ClientInfo;
use crate::mcp::session_registry::SessionRegistry;
use crate::mcp::session_registry::tracking::Registration;
use crate::mcp::session_registry::tracking::RequestGuard;
use crate::mcp::session_registry::tracking::Tracking as _;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::peek::{initialize_client_info, is_jsonrpc_response};
use crate::mcp::transport_checks::routing::session_id_header;
use crate::mcp::transport_handler::TransportPorts;

// the try block: the lock, the guard, the dispatch and the finally that releases the guard
impl<Ports: TransportPorts> Flow<'_, Ports> {
    pub(super) async fn execute(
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
