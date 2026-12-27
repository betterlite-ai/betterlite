use std::sync::Arc;

use axum::middleware::from_fn_with_state;
use axum::{Extension, Router};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_server_spend::daily_activity_router;
use betterlite_server_spend::user_agent_analytics;
use betterlite_server_spend::user_agent_analytics::state::UserAgentAnalyticsState;
use betterlite_server_spend::user_agent_analytics::store::{
    PostgresAnalyticsStore, UserAgentAnalyticsStore,
};

use crate::app::spend::cli_writer_store;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::cache_activity_routes;
use crate::cache_activity_routes::store::{CacheActivityStore, DatabaseCacheActivityStore};
use crate::management::gateway_request_activity;
use crate::management::gateway_request_activity::GatewayActivityState;
use crate::management::gateway_request_activity::store::{
    GatewayActivityStore, PostgresActivityStore,
};
use crate::routes::agent_daily_activity;
use crate::state::ServerState;

pub(super) fn guarded_analytics(state: &Arc<ServerState>) -> Router {
    // LiteLLM's route tables omit the six analytics paths, so the route-match gate would answer 404 and they take the shared key check here
    let auth = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    analytics_routes(state).route_layer(from_fn_with_state(auth, auth_route_patterns::stage))
}

fn analytics_routes(state: &ServerState) -> Router {
    user_agent_analytics::routes(UserAgentAnalyticsState {
        store: state.shared.db.as_deref().cloned().map(
            |store| -> Arc<dyn UserAgentAnalyticsStore> {
                Arc::new(PostgresAnalyticsStore { store })
            },
        ),
        clock: Arc::clone(&state.shared.gateway_requests.clock),
    })
}

pub(super) fn activity_routes(
    state: &Arc<ServerState>,
    lookup: Option<Arc<UserLookup>>,
) -> (Router, Router) {
    let gateway =
        gateway_request_activity::router(GatewayActivityState {
            store: state.shared.db.as_deref().cloned().map(
                |store| -> Arc<dyn GatewayActivityStore> {
                    Arc::new(PostgresActivityStore { store })
                },
            ),
            clock: Arc::clone(&state.shared.gateway_requests.clock),
        });
    let store = cli_writer_store(state);
    let cache = store.map(|writer| -> Arc<dyn CacheActivityStore> {
        Arc::new(DatabaseCacheActivityStore { store: writer })
    });
    let cache_activity = cache_activity_routes::routes(cache);
    let agents = agent_daily_activity::resolver(state, lookup.as_ref());
    let daily = if let Some(users) = lookup {
        let reports = Arc::new(agent_daily_activity::ReportAgents(Arc::clone(&agents)));
        daily_activity_router::routes(agents.rows.stores.clone(), &users, cache_activity, &reports)
    } else {
        tracing::error!("the daily activity reports cannot be built without a user lookup");
        cache_activity
    };
    let analytics = gateway.merge(agent_daily_activity::routes(state).layer(Extension(agents)));
    (daily, analytics)
}
