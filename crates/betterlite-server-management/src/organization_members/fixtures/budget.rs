use async_trait::async_trait;
use axum::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::organization_members::error::{MemberError, MemberStoreError};
use crate::organization_members::service::{BudgetWriteMode, MemberBudgetWrite};

use super::memory::{MemoryMemberStore, lock};

#[derive(Serialize)]
struct DetailBody {
    detail: Detail,
}

#[derive(Serialize)]
struct Detail {
    error: String,
}

// BudgetApiError::BadRequest's own body, so the case sees the shape the route passes through
fn insufficient_budget(max_budget: Decimal) -> MemberError {
    let body = DetailBody {
        detail: Detail {
            error: format!(
                "max_budget must be a non-negative finite number. Received: {max_budget}"
            ),
        },
    };
    let response = (StatusCode::BAD_REQUEST, Json(body));
    MemberError::Budget(Box::new(response.into_response()))
}

// B829's two budget writes over the same in-memory tables
#[async_trait]
impl MemberBudgetWrite for MemoryMemberStore {
    async fn write(
        &self,
        mode: BudgetWriteMode,
        budget_id: &str,
        max_budget: Decimal,
    ) -> Result<(), MemberError> {
        if max_budget.is_sign_negative() {
            return Err(insufficient_budget(max_budget));
        }
        let mut tables = lock(&self.tables);
        match mode {
            BudgetWriteMode::Create => tables.budgets.push(LiteLLMBudgetTable {
                budget_id: Some(budget_id.to_owned()),
                soft_budget: None,
                max_budget: Some(max_budget),
                max_parallel_requests: None,
                tpm_limit: None,
                rpm_limit: None,
                tpd_limit: None,
                model_max_budget: None,
                budget_duration: None,
                allowed_models: Some(Vec::new()),
                temp_budget_increase: None,
                temp_budget_expiry: None,
            }),
            BudgetWriteMode::Update => {
                let Some(row) = tables
                    .budgets
                    .iter_mut()
                    .find(|budget| budget.budget_id.as_deref() == Some(budget_id))
                else {
                    return Err(MemberError::Storage(MemberStoreError::MissingRow));
                };
                row.max_budget = Some(max_budget);
            }
        }
        drop(tables);
        Ok(())
    }
}
