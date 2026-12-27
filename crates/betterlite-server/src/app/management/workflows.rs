mod error;
mod events;
mod rows;
mod runs;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;

use self::rows::PostgresWorkflows;
use crate::state::ServerState;
use crate::workflow_events::WorkflowEventsState;
use crate::workflow_events::store::WorkflowEventStore;
use crate::workflow_runs::WorkflowRunsState;
use crate::workflow_runs::store::WorkflowRunStore;
use crate::{workflow_events, workflow_runs};

// the paths both routers register, for the route gate and the dependency-style 401
pub(crate) const WORKFLOW_ROUTES: [&str; 4] = [
    "/v1/workflows/runs",
    "/v1/workflows/runs/{run_id}",
    "/v1/workflows/runs/{run_id}/events",
    "/v1/workflows/runs/{run_id}/messages",
];

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let (runs, events) = state.shared.db.as_ref().map_or((None, None), |store| {
        let tables = Arc::new(PostgresWorkflows {
            // Ownership checks and sequence allocation must see the preceding commit.
            stores: RoutedStores::writer_only(Arc::clone(store)),
            publish: redis_config_change_publisher(state.shared.redis.usage.clone()),
        });
        let run_store: Arc<dyn WorkflowRunStore> = Arc::<PostgresWorkflows>::clone(&tables);
        let event_store: Arc<dyn WorkflowEventStore> = tables;
        (Some(run_store), Some(event_store))
    });
    let run_routes = workflow_runs::router::router(WorkflowRunsState {
        store: runs.as_ref().map(Arc::clone),
    });
    let event_routes = workflow_events::router::router(WorkflowEventsState { runs, events });
    router.merge(run_routes).merge(event_routes)
}
