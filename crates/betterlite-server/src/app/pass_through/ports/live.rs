mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_passthrough::passthrough_vertex_live::{
    LIVE_ENDPOINT, LiveFailurePort, LiveModelPort,
};
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_refresh::CredentialRefresh;
use tokio_util::task::TaskTracker;

use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::route_hooks::post_call_failure_hook;
use crate::proxy_logging::state::{FailureCall, ProxyLogging};
use crate::router_views::RouterViews;
use crate::server::chat_setup::vertex_embedding::credential_parts;
use crate::server::chat_setup::vertex_embedding::executor::VertexCredentialExecutor;
use crate::state::ServerState;

// LiteLLM keeps one module-level VertexBase for the Live route; the HTTP routes' per-call caches load through the same executor
pub struct LivePorts {
    pub models: Arc<LiveModelAdapter>,
    pub failures: Arc<LiveFailureAdapter>,
    pub clock: Arc<dyn CredentialClock>,
    pub executor: Arc<VertexCredentialExecutor>,
    pub tokens: Arc<CredentialRefresh>,
}

#[must_use]
pub fn live_ports(state: &ServerState, tasks: TaskTracker) -> LivePorts {
    let shared = &state.shared;
    let (clock, executor) =
        credential_parts(&state.config, &shared.client, &shared.aws_credentials);
    let cache = Arc::new(CredentialCache::new(
        Arc::clone(&clock),
        Arc::<VertexCredentialExecutor>::clone(&executor),
    ));
    LivePorts {
        models: Arc::new(LiveModelAdapter {
            views: Arc::clone(&shared.router_views),
        }),
        failures: Arc::new(LiveFailureAdapter {
            logging: Arc::clone(&shared.proxy_logging),
        }),
        clock,
        executor,
        tokens: Arc::new(CredentialRefresh::new(cache, tasks)),
    }
}

// llm_router is read on every setup frame, so a router the database sync installs later is the one asked
pub struct LiveModelAdapter {
    pub views: Arc<RouterViews>,
}

impl LiveModelPort for LiveModelAdapter {
    fn model_list(&self) -> Vec<DeploymentSpec> {
        let Some(view) = self.views.current() else {
            return Vec::new();
        };
        let snapshot = view.router.catalog_snapshot();
        let indexes = view.router.indexes_snapshot();
        let queries = view.router.catalog_queries(&snapshot, &indexes);
        queries
            .lookup
            .get_model_list(None, None)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "the Vertex Live model list read failed");
                Vec::new()
            })
    }
}

pub struct LiveFailureAdapter {
    pub logging: Arc<ProxyLogging>,
}

#[async_trait]
impl LiveFailurePort for LiveFailureAdapter {
    async fn post_call_failure(&self, auth: &UserAPIKeyAuth, error_text: &str) {
        let mut request_data = JsonMap::new();
        let error = ProxyHookError::Other(error_text.to_owned());
        let call = FailureCall {
            request_data: &mut request_data,
            error: &error,
            auth,
            key: FailureKey {
                // the WebSocket key's request_route is the socket path, and this route serves only that one
                request_route: Some(LIVE_ENDPOINT.to_owned()),
                team_id: team_id(auth).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route: None,
            traceback: None,
            logging: None,
        };
        // LiteLLM awaits the hook and closes the socket whatever it answers
        let _replacement = post_call_failure_hook(&self.logging, call).await;
    }
}
