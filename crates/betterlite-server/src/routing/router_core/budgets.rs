use std::sync::Arc;

use betterlite_config::sections::routing_budgets::Settings;
use betterlite_router::routing_budgets::{BudgetPosition, BudgetStage};

use crate::routing::routing_budgets::slot::Slot;

// RouterBudgetLimiting as Router.__init__ registered it: the router's budget slot and its place in litellm.callbacks
pub(super) struct RouterBudgets {
    slot: Arc<Slot>,
    position: BudgetPosition,
}

impl RouterBudgets {
    // the check is appended after the listed ones unless listed ahead of prompt_caching, and a group-only affinity check lands after it
    pub(super) const fn new(
        slot: Arc<Slot>,
        settings: Settings,
        affinity_after_listed: bool,
    ) -> Self {
        let position = if affinity_after_listed {
            BudgetPosition::BeforeAffinity
        } else if settings.before_prompt_caching {
            BudgetPosition::BeforePromptAffinity
        } else {
            BudgetPosition::AfterAffinity
        };
        Self { slot, position }
    }

    // each selection loads the slot, so a limiter the first budgeted deployment starts later is seen at once
    pub(super) fn stage(&self) -> Option<BudgetStage<'_>> {
        let installed = self.slot.current.load_full()?;
        Some(BudgetStage {
            filter: installed.filter(None),
            position: self.position,
        })
    }
}
