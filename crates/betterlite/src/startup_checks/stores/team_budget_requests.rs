use std::collections::BTreeSet;

use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use rust_decimal::Decimal;

pub(super) fn update_budget_request(budget_id: &str, amount: Decimal) -> BudgetNewRequest {
    let mut supplied = BTreeSet::new();
    supplied.insert(String::from("max_budget"));
    budget_request(budget_id, Some(Amount(amount)), None, supplied)
}

pub(super) fn clear_budget_request(budget_id: &str) -> BudgetNewRequest {
    let mut supplied = BTreeSet::new();
    supplied.insert(String::from("max_budget"));
    budget_request(budget_id, None, None, supplied)
}

pub(super) fn budget_request(
    budget_id: &str,
    max_budget: Option<Amount>,
    budget_duration: Option<String>,
    supplied: BTreeSet<String>,
) -> BudgetNewRequest {
    BudgetNewRequest {
        budget_id: Some(budget_id.to_owned()),
        max_budget,
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        budget_duration,
        model_max_budget: None,
        budget_reset_at: None,
        supplied,
    }
}
