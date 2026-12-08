use std::mem;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Response};

use super::Flow;
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::session_registry::tracking::{Registration, RequestGuard, Tracking as _};
use crate::mcp::session_registry::{ClientInfo, SessionRegistry};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::peek::{initialize_client_info, is_jsonrpc_response};
use crate::mcp::transport_checks::routing::session_id_header;
use crate::mcp::transport_handler::TransportPorts;

// what one dispatch carries: the try block's own values
pub(super) struct Execution<'flow, Ports: TransportPorts> {
    pub(super) flow: Flow<'flow, Ports>,
    pub(super) session_id: Option<String>,
    pub(super) owner: String,
    pub(super) is_initialize: bool,
    pub(super) body: Body,
}

// the try block: the lock, the guard, the dispatch and the finally that releases the guard
pub(super) async fn execute<Ports>(
    execution: Execution<'_, Ports>,
) -> Result<Response<Body>, McpHttpError>
where
    Ports: TransportPorts,
{
    let Execution {
        flow,
        session_id,
        owner,
        is_initialize,
        body,
    } = execution;
    let stateful = session_id.is_some() || is_initialize;
    let registry = Arc::clone(&flow.transport.registry);
    let guard = session_id
        .as_deref()
        .map_or_else(RequestGuard::default, |id| registry.begin_request(id));
    let mut finish = FinishGuard {
        registry: Arc::clone(&registry),
        guard,
        method_is_delete: flow.parts.method == Method::DELETE,
    };
    let is_jsonrpc = flow.parts.method == Method::POST && is_jsonrpc_response(&flow.peek);
    let locked = stateful
        && session_id.is_some()
        && !is_jsonrpc
        && matches!(flow.parts.method, Method::POST | Method::DELETE);
    let held = match session_id.as_deref() {
        Some(id) if locked => Some(registry.session_lock(id).lock_owned().await),
        _ => None,
    };
    let input = Dispatched {
        session_id: session_id.as_deref(),
        owner: &owner,
        is_initialize,
        guard: &mut finish.guard,
        body,
    };
    let dispatched = dispatch(&flow, input).await;
    drop(held);
    drop(finish);
    Ok(flow.answer(dispatched?).await)
}

// the values one dispatch reads, so the call stays under the argument limit
struct Dispatched<'flow> {
    session_id: Option<&'flow str>,
    owner: &'flow str,
    is_initialize: bool,
    guard: &'flow mut RequestGuard,
    body: Body,
}

// _dispatch: session auth, initialize scope, the gateway handler and the post-dispatch bookkeeping
async fn dispatch<Ports>(
    flow: &Flow<'_, Ports>,
    input: Dispatched<'_>,
) -> Result<Response<Body>, McpHttpError>
where
    Ports: TransportPorts,
{
    let stateful = input.session_id.is_some() || input.is_initialize;
    let existing = if stateful {
        input
            .session_id
            .and_then(|id| flow.transport.registry.session_auth(id))
    } else {
        None
    };
    let session_auth =
        SessionAuth::set_or_update(existing.as_ref(), flow.fields(), input.is_initialize);
    if stateful
        && existing.is_some()
        && flow.parts.method != Method::DELETE
        && let Some(id) = input.session_id
    {
        flow.transport.registry.touch(id);
    }
    let (instructions, server_name) = flow.init_overrides(input.is_initialize).await?;
    let handler = flow.gateway(session_auth.clone(), instructions, server_name);
    let request = flow.request(input.body);
    let response = if stateful {
        flow.transport.stateful.handle(request, handler).await
    } else {
        flow.transport.stateless.handle(request, handler).await
    };
    if stateful
        && input.is_initialize
        && let Some(new_id) = session_id_header(response.headers())
    {
        register_initialize(flow, &new_id, session_auth, input.owner, input.guard);
    }
    if stateful
        && flow.parts.method == Method::DELETE
        && let Some(id) = input.session_id
    {
        flow.transport.registry.remove_tracking(id);
    }
    Ok(response)
}

// the initialize's session record, bound to the owner it came from
fn register_initialize<Ports>(
    flow: &Flow<'_, Ports>,
    new_id: &str,
    session_auth: SessionAuth,
    owner: &str,
    guard: &mut RequestGuard,
) where
    Ports: TransportPorts,
{
    let registration = Registration {
        auth: session_auth,
        owner: owner.to_owned(),
        client_info: client_info_from(&flow.peek),
    };
    let registry = &flow.transport.registry;
    registry.register(new_id, registration, guard);
}

fn client_info_from(bytes: &[u8]) -> Option<ClientInfo> {
    let wire_client = initialize_client_info(bytes)?;
    Some(ClientInfo {
        name: wire_client.name,
        version: wire_client.version,
    })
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
