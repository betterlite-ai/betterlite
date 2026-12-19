use axum::http::StatusCode;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::key_policy_fields::model_budget::validate_model_max_budget;
use betterlite_server_management::proxy_request_contracts::budget::{
    BudgetDeleteRequest, BudgetNewRequest, BudgetRequest,
};

use crate::budget_api::caller::Caller;
use crate::budget_api::error::{BUDGET_ID_REQUIRED, BudgetApiError, EMPTY_BUDGETS};
use crate::budget_api::input::{validate_contract_amounts, validate_duration};
use crate::budget_api::row::{BudgetRow, ConfigList, settings_descriptors};
use crate::budget_api::store::{BudgetStore, BudgetStoreError};
use crate::budget_api::values::{BudgetResetClock, ValuesMode, values_for};

pub struct BudgetContext<'context> {
    pub store: Option<&'context dyn BudgetStore>,
    pub caller: &'context Caller,
}

fn not_allowed(caller: &Caller) -> BudgetApiError {
    BudgetApiError::BadRequest {
        detail: format!(
            "{}, your role={}",
            CommonProxyErrors::NotAllowedAccess.as_str(),
            caller.describe_role()
        ),
    }
}

fn require_admin_view(caller: &Caller) -> Result<(), BudgetApiError> {
    if caller.admin_view {
        return Ok(());
    }
    Err(not_allowed(caller))
}

fn require_proxy_admin(caller: &Caller) -> Result<(), BudgetApiError> {
    if caller.is_proxy_admin() {
        return Ok(());
    }
    Err(not_allowed(caller))
}

// The shared guards both writes run, in the order the source raises them: amounts, duration, model budgets.
fn guard_request(
    request: &BudgetNewRequest,
    clock: &BudgetResetClock<'_>,
) -> Result<(), BudgetApiError> {
    validate_contract_amounts(request.max_budget, request.soft_budget)?;
    validate_duration(request.budget_duration.as_deref(), clock)?;
    let model_max_budget = request.model_max_budget.as_ref().map(|payload| &payload.0);
    validate_model_max_budget(model_max_budget).map_err(|error| BudgetApiError::BadRequest {
        detail: error.to_string(),
    })
}

impl BudgetContext<'_> {
    pub async fn write(
        &self,
        mode: ValuesMode,
        request: BudgetNewRequest,
        clock: &BudgetResetClock<'_>,
    ) -> Result<BudgetRow, BudgetApiError> {
        let store = self.store.ok_or(BudgetApiError::DbNotConnected {
            status: StatusCode::INTERNAL_SERVER_ERROR,
        })?;
        let target = match mode {
            ValuesMode::Create => None,
            ValuesMode::Update => {
                let Some(budget_id) = request.budget_id.as_deref() else {
                    return Err(BudgetApiError::BadRequest {
                        detail: String::from(BUDGET_ID_REQUIRED),
                    });
                };
                Some(budget_id)
            }
        };
        guard_request(&request, clock)?;
        let values = values_for(mode, &request, clock, self.caller.actor())?;
        match target {
            Some(budget_id) => store
                .update(budget_id, values)
                .await?
                .ok_or(BudgetApiError::MissingRow),
            None => match store.create(values).await {
                Ok(row) => Ok(row),
                Err(BudgetStoreError::Duplicate) => {
                    let existing = request.budget_id.as_deref().unwrap_or("None").to_owned();
                    Err(BudgetApiError::Duplicate {
                        budget_id: existing,
                    })
                }
                Err(error) => Err(BudgetApiError::Store(error)),
            },
        }
    }

    pub async fn info(&self, request: BudgetRequest) -> Result<Vec<BudgetRow>, BudgetApiError> {
        let store = self.store.ok_or(BudgetApiError::NoDbConnected)?;
        if request.budgets.is_empty() {
            return Err(BudgetApiError::BadRequest {
                detail: String::from(EMPTY_BUDGETS),
            });
        }
        store
            .find_many(&request.budgets)
            .await
            .map_err(BudgetApiError::Store)
    }

    pub async fn settings(&self, budget_id: &str) -> Result<Vec<ConfigList>, BudgetApiError> {
        let store = self.store.ok_or(BudgetApiError::DbNotConnected {
            status: StatusCode::BAD_REQUEST,
        })?;
        require_admin_view(self.caller)?;
        let row = store
            .find_one(budget_id)
            .await
            .map_err(BudgetApiError::Store)?;
        Ok(settings_descriptors(row.as_ref()))
    }

    pub async fn list(&self) -> Result<Vec<BudgetRow>, BudgetApiError> {
        let store = self.store.ok_or(BudgetApiError::DbNotConnected {
            status: StatusCode::BAD_REQUEST,
        })?;
        require_admin_view(self.caller)?;
        store.list().await.map_err(BudgetApiError::Store)
    }

    pub async fn delete(&self, request: BudgetDeleteRequest) -> Result<BudgetRow, BudgetApiError> {
        let store = self.store.ok_or(BudgetApiError::DbNotConnected {
            status: StatusCode::INTERNAL_SERVER_ERROR,
        })?;
        require_proxy_admin(self.caller)?;
        let deleted = store
            .delete(&request.id)
            .await
            .map_err(BudgetApiError::Store)?;
        deleted.ok_or(BudgetApiError::MissingRow)
    }
}
