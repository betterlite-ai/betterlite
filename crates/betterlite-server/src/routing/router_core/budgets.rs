use std::sync::Arc;

use betterlite_config::sections::routing_budgets::Settings;
use betterlite_router::routing_budgets::{BudgetPosition, BudgetStage};

use crate::routing::routing_budgets::Installed;

// RouterBudgetLimiting as Router.__init__ registered it: the installed runtime and its place in litellm.callbacks
pub(super) struct RouterBudgets {
    installed: Arc<Installed>,
    position: BudgetPosition,
}

impl RouterBudgets {
    // the check is appended after the listed ones unless listed ahead of prompt_caching, and a group-only affinity check lands after it
    pub(super) const fn new(
        installed: Arc<Installed>,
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
        Self {
            installed,
            position,
        }
    }

    pub(super) fn stage(&self) -> BudgetStage<'_> {
        BudgetStage {
            filter: self.installed.filter(None),
            position: self.position,
        }
    }
}
