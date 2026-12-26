use std::sync::Arc;

use axum::Router;

use super::eval_deployments::eval_call_route;
use super::pre_call::pre_call_step;
use crate::api::eval_run_lifecycle_routes::{self, RunLifecycleState};
use crate::api::{eval_mutation_routes, eval_read_create_routes, eval_run_create_list_routes};
use crate::state::ServerState;

mod exceptions;
pub(crate) mod tests;

pub(super) fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let step = pre_call_step(state);
    let routing = eval_call_route(state);
    router
        .merge(eval_read_create_routes::routes(
            state,
            Arc::clone(&step),
            Arc::clone(&routing),
        ))
        .merge(eval_mutation_routes::routes(
            state,
            Arc::clone(&step),
            Arc::clone(&routing),
            Arc::<ServerState>::clone(state),
        ))
        .merge(eval_run_create_list_routes::routes(
            state,
            Arc::clone(&step),
            Arc::clone(&routing),
        ))
        .merge(eval_run_lifecycle_routes::routes(RunLifecycleState::new(
            state, step, routing,
        )))
}
