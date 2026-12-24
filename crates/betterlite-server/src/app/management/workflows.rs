mod error;
mod events;
mod rows;
mod runs;
mod tests;

use std::sync::Arc;

use axum::Router;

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

// proxy_server.py L19994 includes workflow_management_router; B3159 owns the run routes and B3160 the event and message routes
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let (runs, events) = match state.shared.db.as_ref() {
        Some(store) => {
            let tables = Arc::new(PostgresWorkflows {
                store: Arc::clone(store),
            });
            let run_store: Arc<dyn WorkflowRunStore> = Arc::<PostgresWorkflows>::clone(&tables);
            let event_store: Arc<dyn WorkflowEventStore> = tables;
            (Some(run_store), Some(event_store))
        }
        None => (None, None),
    };
    let run_routes = workflow_runs::router::router(WorkflowRunsState {
        store: runs.as_ref().map(Arc::clone),
    });
    let event_routes = workflow_events::router::router(WorkflowEventsState { runs, events });
    router.merge(run_routes).merge(event_routes)
}
