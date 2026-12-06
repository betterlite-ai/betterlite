use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::key_policy_fields::model_budget::validate_model_max_budget;
use betterlite_server_management::proxy_request_contracts::budget::{
    BudgetDeleteRequest, BudgetNewRequest, BudgetRequest,
};

use crate::budget_api::caller::Caller;
use crate::budget_api::error::{
    BUDGET_ID_REQUIRED, BudgetApiError, EMPTY_BUDGETS, NOT_ALLOWED_ACCESS,
};
use crate::budget_api::input::{validate_contract_amounts, validate_duration};
use crate::budget_api::row::{BudgetRow, ConfigList, settings_descriptors};
use crate::budget_api::store::{BudgetStore, BudgetStoreError};
use crate::budget_api::values::{BudgetResetClock, create_values, update_values};

pub struct BudgetContext<'a> {
    pub store: Option<&'a dyn BudgetStore>,
    pub caller: &'a Caller,
}

fn not_allowed(caller: &Caller) -> BudgetApiError {
    BudgetApiError::BadRequest {
        detail: format!(
            "{}, your role={}",
            NOT_ALLOWED_ACCESS,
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

enum ValuesMode {
    Create,
    Update,
}

fn values_for(
    mode: ValuesMode,
    request: &BudgetNewRequest,
    clock: &BudgetResetClock<'_>,
    actor: &str,
) -> Result<BTreeMap<String, JsonData>, BudgetApiError> {
    guard_request(request, clock)?;
    match mode {
        ValuesMode::Create => create_values(request, clock, actor),
        ValuesMode::Update => update_values(request, clock, actor),
    }
}

impl BudgetContext<'_> {
    fn require_store(&self, status: StatusCode) -> Result<&dyn BudgetStore, BudgetApiError> {
        match self.store {
            Some(store) => Ok(store),
            None => Err(BudgetApiError::DbNotConnected { status }),
        }
    }

    pub async fn create(
        &self,
        request: BudgetNewRequest,
        clock: &BudgetResetClock<'_>,
    ) -> Result<BudgetRow, BudgetApiError> {
        let store = self.require_store(StatusCode::INTERNAL_SERVER_ERROR)?;
        let values = values_for(ValuesMode::Create, &request, clock, self.caller.actor())?;
        match store.create(values).await {
            Ok(row) => Ok(row),
            Err(BudgetStoreError::Duplicate) => {
                let budget_id = request.budget_id.as_deref().unwrap_or("None").to_owned();
                Err(BudgetApiError::Duplicate { budget_id })
            }
            Err(error) => Err(BudgetApiError::Store(error)),
        }
    }

    pub async fn update(
        &self,
        request: BudgetNewRequest,
        clock: &BudgetResetClock<'_>,
    ) -> Result<BudgetRow, BudgetApiError> {
        let store = self.require_store(StatusCode::INTERNAL_SERVER_ERROR)?;
        let Some(budget_id) = request.budget_id.as_deref() else {
            return Err(BudgetApiError::BadRequest {
                detail: String::from(BUDGET_ID_REQUIRED),
            });
        };
        let values = values_for(ValuesMode::Update, &request, clock, self.caller.actor())?;
        store
            .update(budget_id, values)
            .await?
            .ok_or(BudgetApiError::MissingRow)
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
        let store = self.require_store(StatusCode::BAD_REQUEST)?;
        require_admin_view(self.caller)?;
        let row = store
            .find_one(budget_id)
            .await
            .map_err(BudgetApiError::Store)?;
        Ok(settings_descriptors(row.as_ref()))
    }

    pub async fn list(&self) -> Result<Vec<BudgetRow>, BudgetApiError> {
        let store = self.require_store(StatusCode::BAD_REQUEST)?;
        require_admin_view(self.caller)?;
        store.list().await.map_err(BudgetApiError::Store)
    }

    pub async fn delete(&self, request: BudgetDeleteRequest) -> Result<BudgetRow, BudgetApiError> {
        let store = self.require_store(StatusCode::INTERNAL_SERVER_ERROR)?;
        require_proxy_admin(self.caller)?;
        let deleted = store
            .delete(&request.id)
            .await
            .map_err(BudgetApiError::Store)?;
        deleted.ok_or(BudgetApiError::MissingRow)
    }
}
