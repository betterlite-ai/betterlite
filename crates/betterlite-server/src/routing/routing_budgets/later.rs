use std::sync::{Arc, PoisonError};

use super::applied::applied_windows;
use super::logger::register;
use super::slot::Context;
use super::start::{finish, launch};

// add_optional_pre_call_checks(["router_budget_limiting"]) from add_deployment or set_optional_pre_call_checks: a limiter over the router's whole model list, appended to litellm.callbacks
pub(super) async fn install_later(context: Arc<Context>) {
    let Some(state) = context.owner.upgrade() else {
        return;
    };
    let slot = &state.routing_budgets;
    let Some(windows) = applied_windows(&state, context.parser()) else {
        // nothing built, so the queue clears for the next deployment or list
        let _cleared = finish(slot, None);
        return;
    };
    let built = launch(&state, &context.tasks, windows, Arc::clone(&context.clock)).await;
    let Some(installed) = finish(slot, built) else {
        return;
    };
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    register(&installed.runtime, &mut registry);
    drop(registry);
}
