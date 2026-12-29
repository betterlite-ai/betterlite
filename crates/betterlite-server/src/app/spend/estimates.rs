use std::sync::Arc;

use betterlite_config::provider_budget_view::ProviderBudgetConfig;
use indexmap::IndexMap;

use crate::app::inference::router_calls::slot::chat_calls;
use crate::routing::routing_budgets::provider_reads;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::spend::estimates::ports::{ConfiguredRouter, EstimateRouterPort, SystemClock};
use crate::spend::estimates::router::{EstimatesState, RouterSnapshot};
use crate::state::ServerState;

pub(super) fn estimates(state: &ServerState) -> Option<Arc<EstimatesState>> {
    let cost = state
        .cost_service
        .service
        .as_ref()
        .inspect_err(|error| tracing::error!(%error, "spend reports need the cost service"))
        .ok()?;
    let calls = chat_calls(state)
        .inspect_err(|error| tracing::error!(%error, "spend reports need the chat tokenizer"))
        .ok()?;
    Some(Arc::new(EstimatesState {
        cost: Arc::clone(cost),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::clone(&calls.counter),
        }),
        router: estimate_router(state),
        clock: Arc::new(SystemClock),
    }))
}

// The estimate handler reads deployments in router order, including duplicate groups and their aliases.
fn estimate_router(state: &ServerState) -> RouterSnapshot {
    let handle = Arc::clone(&state.shared.router);
    let budget_limiter = provider_reads(state);
    let budgets = &state.config.sections.budget_windows.provider_budget_config;
    let provider_budget_config = budgets.as_ref().map(|entries| {
        entries
            .iter()
            .map(|(name, budget)| {
                let config = ProviderBudgetConfig {
                    max_budget: budget.limit,
                    budget_duration: budget.duration.clone(),
                };
                (name.clone(), config)
            })
            .collect::<IndexMap<_, _>>()
    });
    Arc::new(move || -> Option<Arc<dyn EstimateRouterPort>> {
        let router = handle.get()?;
        Some(Arc::new(ConfiguredRouter {
            catalog: router.catalog_snapshot(),
            model_group_alias: router.indexes_snapshot().aliases.clone(),
            provider_budget_config: provider_budget_config.clone(),
            budget_limiter: budget_limiter.clone(),
        }))
    })
}
