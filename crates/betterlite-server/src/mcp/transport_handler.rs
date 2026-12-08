pub mod errors;
pub mod routes;
mod shared;
pub mod sse;
pub mod streamable;

#[cfg(test)]
#[path = "transport_handler/tests/support.rs"]
pub(crate) mod test_support;

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::request::Parts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::request_context::allowlist::McpClientAllowlist;
use betterlite_mcp::toolset_scope::ToolsetScopeError;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use tokio::task::JoinSet;

use self::errors::Failure;
use crate::mcp::auth_challenge::ChallengePorts;
use crate::mcp::gateway_server::OperationsPort;
use crate::mcp::modern_transport::ModernTransport;
use crate::mcp::request_admission::Admitted;
use crate::mcp::session_registry::tracking::Tracking as _;
use crate::mcp::session_registry::{SessionRegistry, SystemClock, TrackingState};
use crate::mcp::sse_transport::SseTransport;
use crate::mcp::stream_transport::StreamTransport;

pub use self::shared::RequestFacts;

// extract_mcp_auth_context's inputs: the request the admission reads and the route it authorizes
pub struct AdmitRequest<'request> {
    pub parts: &'request Parts,
    pub route: &'request str,
}

// what lives outside this module, in the shape B8592's own ports hand to the transport
pub trait TransportPorts: ChallengePorts + 'static {
    type Operations: OperationsPort;

    fn admit(
        &self,
        request: AdmitRequest<'_>,
    ) -> impl Future<Output = Result<Admitted, Failure>> + Send;
    fn client_ip(&self, parts: &Parts) -> Option<String>;
    fn request_facts(&self, parts: &Parts) -> RequestFacts;
    fn apply_toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
        toolset_id: &str,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, ToolsetScopeError>> + Send;
    fn toolset_server_ids(
        &self,
        toolset_id: &str,
    ) -> impl Future<Output = Result<BTreeSet<String>, ToolsetScopeError>> + Send;
    fn client_allowlist(&self) -> Option<McpClientAllowlist>;
    fn cors_origins(&self) -> Vec<String>;
    fn configured_versions(&self) -> Vec<SpecVersion>;
    fn operations(&self) -> Self::Operations;
}

// LiteLLM's two streamable managers, the modern single-exchange transport and the legacy SSE transport
pub struct McpTransport<Ports: TransportPorts> {
    ports: Ports,
    stateless: StreamTransport,
    stateful: Arc<StreamTransport>,
    modern: ModernTransport,
    sse: SseTransport,
    registry: Arc<SessionRegistry>,
    cleanup: Mutex<Option<JoinSet<()>>>,
}

impl<Ports: TransportPorts> McpTransport<Ports> {
    #[must_use]
    pub fn new(ports: Ports) -> Self {
        let stateful = Arc::new(StreamTransport::new(false));
        Self {
            ports,
            stateless: StreamTransport::new(true),
            stateful: Arc::clone(&stateful),
            modern: ModernTransport,
            sse: SseTransport::new("/mcp/sse/messages"),
            registry: Arc::new(SessionRegistry {
                transport: stateful,
                clock: Arc::new(SystemClock),
                state: Mutex::new(TrackingState::default()),
            }),
            cleanup: Mutex::new(None),
        }
    }

    // ast-grep-ignore: no-one-line-functions - B9950 reads the registry through this accessor
    #[must_use]
    pub fn registry(&self) -> Arc<SessionRegistry> {
        Arc::clone(&self.registry)
    }

    // initialize_session_managers: the cleanup loop starts once and a second start keeps the first task
    pub fn start(&self) {
        let mut slot = self.cleanup.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let registry = Arc::clone(&self.registry);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            registry.run_cleanup().await;
        });
        *slot = Some(tasks);
    }

    // shutdown_session_managers: the loop stops and every live stateful session closes
    pub fn stop(&self) {
        let tasks = {
            let mut slot = self.cleanup.lock().unwrap_or_else(PoisonError::into_inner);
            slot.take()
        };
        if let Some(mut tasks) = tasks {
            tasks.abort_all();
        }
        for id in self.stateful.live_session_ids() {
            let _removed = self.stateful.terminate(&id);
            self.registry.remove_tracking(&id);
        }
    }
}
