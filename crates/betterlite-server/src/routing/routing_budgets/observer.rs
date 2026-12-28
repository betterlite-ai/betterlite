use std::sync::{PoisonError, Weak};

use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_router::routing_budgets::BudgetObserver;
use rust_decimal::Decimal;

use crate::state::ServerState;

// RouterBudgetLimiting._track_provider_remaining_budget_prometheus over the live callback registry; the state is weak because it holds the router services this gauge sits in
pub struct ProviderBudgetGauge {
    pub state: Weak<ServerState>,
}

impl BudgetObserver for ProviderBudgetGauge {
    fn provider_budget(&self, provider: &str, spend: Decimal, limit: Decimal) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        // _get_prometheus_logger_from_callbacks walks the success and global lists; the guard ends with this statement
        let listed = state
            .shared
            .callbacks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .phase_identities(CallbackPhase::Success)
            .any(|entry| matches!(entry.class_name.as_str(), "PrometheusLogger" | "prometheus"));
        if !listed {
            return;
        }
        // the lookup builds the shared hooks and their collectors on first use, so it waits for a listed prometheus
        let Some(hooks) = state.callback_loggers.prometheus() else {
            return;
        };
        hooks.track_provider_remaining(provider, spend, limit);
    }
}
