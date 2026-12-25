use std::sync::{Arc, PoisonError};

use betterlite_router::budget_windows::budget::DeploymentLimits;
use betterlite_router::budget_windows::service::BudgetWindows;

use super::limits::spec_limits;
use super::logger::register;
use super::slot::Context;
use super::start::{finish, launch};
use crate::routing::budget_windows::PeriodParser;
use crate::state::ServerState;

// add_optional_pre_call_checks(["router_budget_limiting"]) from add_deployment: a limiter over the router's whole model list, appended to litellm.callbacks
pub(super) async fn install_later(context: Arc<Context>) {
    let Some(state) = context.owner.upgrade() else {
        return;
    };
    let windows = catalog_windows(&state, context.parser());
    let built = launch(&state, &context.tasks, windows, Arc::clone(&context.clock)).await;
    let Some(installed) = finish(&state.routing_budgets, built) else {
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

// _init_deployment_budgets over the published catalog, which holds every deployment with an id, a limit and a duration
fn catalog_windows(state: &ServerState, parser: PeriodParser<'_>) -> BudgetWindows {
    let limits: Vec<DeploymentLimits> = state
        .shared
        .router
        .get()
        .map(|router| {
            router
                .catalog_snapshot()
                .models
                .iter()
                .map(|spec| spec_limits(spec, parser))
                .collect()
        })
        .unwrap_or_default();
    BudgetWindows::new(None, None, &limits)
}
