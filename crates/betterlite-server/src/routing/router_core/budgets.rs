use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_router::routing_budgets::{BudgetPosition, BudgetStage};
use betterlite_router::static_eligibility::optional::OptionalPreCallCheck;

use crate::routing::routing_budgets::observer::ProviderBudgetGauge;
use crate::routing::routing_budgets::slot::Slot;
use crate::state::ServerState;

// RouterBudgetLimiting as the router holds it: the slot startup, a later list or the first budgeted deployment fills, and its place in litellm.callbacks
pub(crate) struct RouterBudgets {
    slot: Arc<Slot>,
    gauge: ProviderBudgetGauge,
    affinity_after_listed: bool,
    // add_optional_pre_call_checks registers in list order, so the list that adds the check says whether it filters ahead of prompt caching
    before_prompt_caching: AtomicBool,
}

impl RouterBudgets {
    // Router.__init__ reads the config's list, and the slot is the one the router owns
    pub(super) fn new(state: &Arc<ServerState>, affinity_after_listed: bool) -> Self {
        Self {
            slot: Arc::clone(&state.routing_budgets),
            gauge: ProviderBudgetGauge {
                state: Arc::downgrade(state),
            },
            affinity_after_listed,
            before_prompt_caching: AtomicBool::new(
                state.config.sections.routing_budgets.before_prompt_caching,
            ),
        }
    }

    // each selection loads the slot, so a limiter started later is seen at once; the check is appended after the listed ones unless listed ahead of prompt_caching, and a group-only affinity check lands after it
    pub(super) fn stage(&self) -> Option<BudgetStage<'_>> {
        let installed = self.slot.current.load_full()?;
        let position = if self.affinity_after_listed {
            BudgetPosition::BeforeAffinity
        } else if self.before_prompt_caching.load(Ordering::Relaxed) {
            BudgetPosition::BeforePromptAffinity
        } else {
            BudgetPosition::AfterAffinity
        };
        Some(BudgetStage {
            filter: installed.filter(Some(&self.gauge)),
            position,
        })
    }

    // set_optional_pre_call_checks: a list naming router_budget_limiting adds the limiter only while the router has none
    pub(crate) fn wants_install(&self, requested: &[OptionalPreCallCheck]) -> bool {
        let Some(budget) = requested
            .iter()
            .position(|check| *check == OptionalPreCallCheck::RouterBudgetLimiting)
        else {
            return false;
        };
        if self.slot.current.load().is_some() {
            return false;
        }
        let caching = requested
            .iter()
            .position(|check| *check == OptionalPreCallCheck::PromptCaching);
        let ahead = caching.is_some_and(|second| budget < second);
        self.before_prompt_caching.store(ahead, Ordering::Relaxed);
        true
    }
}
