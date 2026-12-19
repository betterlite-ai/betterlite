use crate::member_budget_patch::record::BudgetRecord;

// A LiteLLM_BudgetTable row with every column unset, for tests and the member writers that seed rows.
#[must_use]
pub fn budget_row(budget_id: &str) -> BudgetRecord {
    BudgetRecord {
        budget_id: budget_id.to_owned(),
        max_budget: None,
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        model_max_budget: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_models: None,
        temp_budget_increase: None,
        temp_budget_expiry: None,
    }
}
