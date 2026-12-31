mod tests;

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use axum::Router;
use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_db::gateway_request_tracking::SystemClock;
use betterlite_db::model_usage_reads::ModelUsageReads;
use betterlite_db::model_usage_reads::postgres::PostgresModelUsageReads;
use betterlite_openapi::docs_settings::DocsUrls;
use betterlite_router::adaptive_selection::StateSnapshot;
use betterlite_server_management::model_insights_routes::{
    self, MODEL_INSIGHT_TASKS_PATH, MODEL_INSIGHTS_PATH, ModelInsightsState,
};
use betterlite_server_ops::reload_routes::{
    self, BETA_HEADERS_RELOAD_PATH, BETA_HEADERS_SCHEDULE_PATH, BETA_HEADERS_STATUS_PATH,
    COST_MAP_RELOAD_PATH, COST_MAP_SCHEDULE_PATH, COST_MAP_SOURCE_PATH, COST_MAP_STATUS_PATH,
    ReloadRoutesState,
};
use betterlite_server_ops::root_routes::{
    self, ADAPTIVE_ROUTER_STATE_PATH, AdaptiveRouterSnapshots, FRESH_ROUTER, HOME_PATH,
    RootRouteState, RouterLive,
};
use betterlite_server_spend::model_metrics_routes::store::{
    ModelMetricsStore, PostgresModelMetricsStore,
};
use betterlite_server_spend::model_metrics_routes::{
    self, EXCEPTIONS_PATH, METRICS_PATH, ModelMetricsState, SLOW_RESPONSES_PATH,
    STREAMING_METRICS_PATH,
};
use chrono::Utc;

use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;
use crate::state::shared::StrategiesSlot;

pub(crate) const PATHS: [&str; 15] = [
    HOME_PATH,
    ADAPTIVE_ROUTER_STATE_PATH,
    COST_MAP_RELOAD_PATH,
    COST_MAP_SCHEDULE_PATH,
    COST_MAP_STATUS_PATH,
    COST_MAP_SOURCE_PATH,
    BETA_HEADERS_RELOAD_PATH,
    BETA_HEADERS_SCHEDULE_PATH,
    BETA_HEADERS_STATUS_PATH,
    STREAMING_METRICS_PATH,
    METRICS_PATH,
    SLOW_RESPONSES_PATH,
    EXCEPTIONS_PATH,
    MODEL_INSIGHTS_PATH,
    MODEL_INSIGHT_TASKS_PATH,
];

// LiteLLM's llm_router.adaptive_routers, read per request since the database sync can install the router after mount
struct LiveAdaptiveRouters {
    router: Arc<RouterHandle>,
    strategies: StrategiesSlot,
    // weak, since the mounted routes must not keep the server state alive
    server: Weak<ServerState>,
}

#[async_trait]
impl AdaptiveRouterSnapshots for LiveAdaptiveRouters {
    fn snapshots(&self) -> Vec<Vec<StateSnapshot>> {
        let Some(live) = self.strategies.get() else {
            return Vec::new();
        };
        if self.router.get().is_none() {
            return Vec::new();
        }
        live.registration.published.load().adaptive_snapshots()
    }

    // no gateway path records adaptive feedback yet, so only the persistence queue holds live counts
    async fn live(&self, router_name: &str) -> RouterLive {
        let installed = self
            .server
            .upgrade()
            .and_then(|server| server.adaptive_persistence.installed(router_name));
        let queue = match installed {
            Some(service) => service.queue_size().await,
            None => FRESH_ROUTER.queue,
        };
        RouterLive {
            feedback: FRESH_ROUTER.feedback,
            feedback_contexts_live: FRESH_ROUTER.feedback_contexts_live,
            queue,
        }
    }
}

pub(crate) fn mount_models(router: Router, state: &Arc<ServerState>, docs: &DocsUrls) -> Router {
    let shared = &state.shared;
    let adaptive = RootRouteState {
        adaptive_routers: Arc::new(LiveAdaptiveRouters {
            router: Arc::clone(&shared.router),
            strategies: Arc::clone(&shared.strategies),
            server: Arc::downgrade(state),
        }),
    };
    // the timer checks' own instances, so a status route reports the reloads this pod ran
    let reloads = ReloadRoutesState {
        config: shared.model_sync.reload_config.clone(),
        catalog: Arc::clone(&shared.model_sync.catalog_reload),
        beta_headers: Arc::<BetaConfigLoader>::clone(&shared.model_sync.beta_headers),
        reloads: Arc::clone(&shared.periodic_reloads),
        clock: Arc::new(Utc::now),
    };
    let mut models = router
        .merge(root_routes::adaptive_router_routes(adaptive))
        .merge(reload_routes::routes(reloads))
        .merge(usage_routes(state));
    // Starlette answers "/" with the docs route registered first, and axum panics on a second "/" route
    if !docs.serves_root() {
        models = models.merge(root_routes::home_routes());
    }
    models
}

// the model metrics and model insights reads, both over the shared database
fn usage_routes(state: &ServerState) -> Router {
    let shared = &state.shared;
    let alert_settings = &state.config.sections.alert_settings;
    let metrics = ModelMetricsState {
        store: shared.db.as_ref().map(|db| -> Arc<dyn ModelMetricsStore> {
            Arc::new(PostgresModelMetricsStore {
                store: Arc::clone(db),
            })
        }),
        clock: Arc::new(SystemClock),
        alerting_threshold_seconds: alert_settings.alerting_threshold_seconds,
    };
    let insights = ModelInsightsState {
        reads: shared.db.as_ref().map(|db| -> Arc<dyn ModelUsageReads> {
            Arc::new(PostgresModelUsageReads {
                store: Arc::clone(db),
            })
        }),
        clock: Arc::new(SystemClock),
    };
    model_metrics_routes::routes(metrics).merge(model_insights_routes::routes(insights))
}
