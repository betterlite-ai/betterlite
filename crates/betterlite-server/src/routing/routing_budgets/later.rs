use std::sync::{Arc, PoisonError};

use super::logger::register_budget_logger;
use super::router_windows;
use super::slot::Context;
use super::start::{finish, launch};

// add_optional_pre_call_checks(["router_budget_limiting"]) from add_deployment or set_optional_pre_call_checks: a limiter over the router's whole model list, appended to litellm.callbacks
pub(super) async fn install_later(context: Arc<Context>) {
    let Some(state) = context.owner.upgrade() else {
        return;
    };
    // the list names the check, so the limiter is built even when no budget exists yet
    let windows = router_windows(&state, context.parser(), false).unwrap_or_default();
    let built = launch(&state, &context.tasks, windows, Arc::clone(&context.clock)).await;
    if finish(&state.routing_budgets, built).is_none() {
        return;
    }
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    register_budget_logger(&state, &mut registry);
    drop(registry);
}
