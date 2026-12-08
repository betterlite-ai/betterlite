use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::context::EndUserBudgetPort;
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_end_users::check::BUDGET_EXCEEDED_STATUS;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auxiliary_routes::INFO_ROUTES;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::spend_rows::key::END_USER_COUNTER_PREFIX;
use rust_decimal::Decimal;

use crate::budget_services::BudgetServices;
use crate::shadow_evaluation::pipeline::JobSpendReader;

// B2321's current spend behind the tenant and team readers; the cell is read per call, and an empty cell refuses the read as Unverifiable, the 503, never a zero
pub(super) struct CentralSpend {
    pub(super) budget: Arc<Mutex<Option<Arc<BudgetServices>>>>,
}
#[async_trait]
impl SpendReader for CentralSpend {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        let reader = spend_reader(&self.budget, query.counter_key)?;
        // the exposed pair reads without a window, so max_budget only decides its floor recheck
        let max_budget = query.max_budget.unwrap_or(Decimal::MAX);
        reader
            .read_spend(query.counter_key, query.fallback_spend, max_budget)
            .await
    }
}

// B739's end-user budget check over the one spend counter pair; the cell is read per call, and an empty cell refuses the read as Unverifiable, never a zero
pub(super) struct EndUserBudgets {
    pub(super) budget: Arc<Mutex<Option<Arc<BudgetServices>>>>,
}
#[async_trait]
impl EndUserBudgetPort for EndUserBudgets {
    async fn check_budget(
        &self,
        end_user: &LiteLLMEndUserTable,
        route: &str,
    ) -> Result<(), CommonChecksError> {
        if INFO_ROUTES.contains(&route) {
            return Ok(());
        }
        let Some(budget) = end_user.litellm_budget_table.as_ref() else {
            return Ok(());
        };
        let Some(max_budget) = budget.max_budget else {
            return Ok(());
        };
        let counter_key = format!("{END_USER_COUNTER_PREFIX}{}", end_user.user_id);
        let reader = spend_reader(&self.budget, &counter_key)?;
        let current = reader
            .read_spend(&counter_key, end_user.spend, max_budget)
            .await?;
        if current <= max_budget {
            return Ok(());
        }
        Err(CommonChecksError::Failure(Box::new(
            AuthFailure::BudgetExceeded {
                message: format!(
                    "ExceededBudget: End User={0} over budget. Spend={1}, Budget={2}",
                    end_user.user_id, current, max_budget
                ),
                status_code: Some(BUDGET_EXCEEDED_STATUS),
                llm_provider: String::new(),
            },
        )))
    }
}

// another pod's counter may hold spend this pod never saw, so no reader is a 503, never a zero
fn spend_reader(
    budget: &Mutex<Option<Arc<BudgetServices>>>,
    counter_key: &str,
) -> Result<Arc<dyn JobSpendReader>, SpendReadError> {
    let services = budget
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    services
        .and_then(|shared| shared.spend_counters())
        .map(|counters| counters.reader)
        .ok_or_else(|| SpendReadError::Unverifiable {
            counter_key: counter_key.to_owned(),
        })
}
