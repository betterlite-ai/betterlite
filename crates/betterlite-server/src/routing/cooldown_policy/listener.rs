use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::logging_failure::deployment::{
    DeploymentFailureEvent, DeploymentFailureListener,
};
use betterlite_router::cooldown_policy::failed_call::FailedCall;
use betterlite_router::cooldown_policy::service::{
    CooldownAttempt, CooldownPolicyService, CooldownSource,
};
use betterlite_router::router_observations::RouterObservations;
use betterlite_router::router_observations::failure::on_async_failure;
use betterlite_router::router_observations::logged::async_failure_event;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use chrono::{DateTime, Utc};

use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

// Router.deployment_callback_on_failure and async_deployment_callback_on_failure over the routing runtime's services
pub struct RouterFailures {
    pub cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub router: Arc<RouterHandle>,
    pub clock: fn() -> DateTime<Utc>,
}

impl RouterFailures {
    // without the routing runtime there are no router callbacks, and B10374 already refuses to serve then
    #[must_use]
    pub fn of_server(state: &ServerState) -> Option<Self> {
        let runtime = state.token_limits.as_ref()?;
        Some(Self {
            cooldowns: Arc::clone(&runtime.cooldowns),
            counters: Arc::clone(&runtime.counters),
            router: Arc::clone(&state.shared.router),
            clock: Utc::now,
        })
    }

    async fn cool(&self, router: &ProxyRouter, event: &DeploymentFailureEvent<'_>, now: i64) {
        let Some(failed) = FailedCall::from_logging(event.state, event.exception, now) else {
            return;
        };
        let attempt = CooldownAttempt {
            deployment_id: &failed.deployment_id,
            failure: &failed.failure,
            exception: &failed.exception,
            header_retry_after: failed.header_retry_after,
            requested_model_group: failed.requested_model_group.as_deref(),
        };
        // the lookup holds the router's provider closure, which is not Sync, so it ends before the await
        let cooling = {
            let snapshot = router.catalog_snapshot();
            let indexes = router.indexes_snapshot();
            let queries = router.catalog_queries(&snapshot, &indexes);
            self.cooldowns
                .cool_deployment(&queries.lookup, CooldownSource::Callback(&attempt))
        };
        // boxed as SetCooldown boxes it: inlined, the listener's future overflows rustc's layout query depth (run 51696389421)
        if let Err(error) = Box::pin(cooling).await {
            tracing::error!(%error, "deployment_callback_on_failure could not cool the deployment");
        }
    }
}

#[async_trait]
impl DeploymentFailureListener for RouterFailures {
    async fn deployment_failed(&self, event: &DeploymentFailureEvent<'_>) {
        let Some(router) = self.router.get() else {
            return;
        };
        let now = (self.clock)();
        self.cool(&router, event, now.timestamp_millis()).await;
        let observations = RouterObservations {
            counters: self.counters.as_ref(),
        };
        if let Err(error) = on_async_failure(&observations, &async_failure_event(event.state), now)
        {
            tracing::error!(%error, "async_deployment_callback_on_failure could not count the request");
        }
    }
}
