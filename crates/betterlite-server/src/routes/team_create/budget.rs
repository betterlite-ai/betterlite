use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_server_management::key_policy_fields::{microsecond_precision, zulu_datetime};
use betterlite_server_management::member_row_write::error::MemberRowWriteError;
use betterlite_server_management::member_row_write::ports::{
    MemberBudgetRequest, MemberBudgetSelection,
};
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_management::team_member_budgets::error::{
    BudgetWriteError, TeamMemberBudgetError,
};
use betterlite_server_management::team_member_budgets::ports::MemberBudgetWrites;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::error::BudgetApiError;
use betterlite_server_spend::budget_api::row::BudgetRow;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::store::BudgetStore;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode, amount_value};
use serde_json::Number;

// The create and update the team flow reaches, over the same budget table /budget/new writes through.
pub(super) struct TeamBudgetWrites<'store> {
    pub store: &'store dyn BudgetStore,
    pub actor: String,
    pub clock: BudgetResetClock<'store>,
}

impl TeamBudgetWrites<'_> {
    async fn write(
        &self,
        mode: ValuesMode,
        request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        let caller = Caller {
            user_id: Some(self.actor.clone()),
            user_role: None,
            admin_view: true,
        };
        let context = BudgetContext {
            store: Some(self.store),
            caller: &caller,
        };
        let row = context
            .write(mode, request, &self.clock)
            .await
            .map_err(|error| rejected(&error))?;
        row.budget_id.ok_or_else(missing_budget_id)
    }
}

fn missing_budget_id() -> TeamMemberBudgetError {
    TeamMemberBudgetError::Budget(BudgetWriteError::Rejected {
        detail: String::from("the budget row has no budget id"),
    })
}

fn rejected(error: &BudgetApiError) -> TeamMemberBudgetError {
    TeamMemberBudgetError::Budget(BudgetWriteError::Rejected {
        detail: error.to_string(),
    })
}

#[async_trait]
impl MemberBudgetWrites for TeamBudgetWrites<'_> {
    async fn new_budget(&self, request: BudgetNewRequest) -> Result<String, TeamMemberBudgetError> {
        self.write(ValuesMode::Create, request).await
    }

    async fn update_budget(
        &self,
        request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        self.write(ValuesMode::Update, request).await
    }
}

// B862's member budget selection over the same store: share the team default, clone it, or create.
pub(super) struct TeamBudgetSelection<'store> {
    pub store: &'store dyn BudgetStore,
    pub clock: BudgetResetClock<'store>,
}

impl TeamBudgetSelection<'_> {
    async fn shared_or_cloned(
        &self,
        default_id: &str,
        actor: &str,
        duration: Option<&str>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        let Some(found) = self
            .store
            .find_one(default_id)
            .await
            .map_err(|error| MemberRowWriteError::Budget(Box::new(error)))?
        else {
            return Ok(None);
        };
        let Some(duration) = duration else {
            return Ok(Some(default_id.to_owned()));
        };
        let values = cloned_values(&found, actor, duration, &self.clock)?;
        let created = self
            .store
            .create(values)
            .await
            .map_err(|error| MemberRowWriteError::Budget(Box::new(error)))?;
        Ok(created.budget_id)
    }
}

#[async_trait]
impl MemberBudgetSelection for TeamBudgetSelection<'_> {
    async fn resolve<'call>(
        &self,
        request: &'call MemberBudgetRequest<'call>,
        _session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        let explicit = request.max_budget_in_team.is_some() || request.allowed_models.is_some();
        if let Some(default_id) = request.default_team_budget_id
            && !explicit
        {
            return self
                .shared_or_cloned(default_id, request.actor, request.budget_duration)
                .await;
        }
        if !explicit && request.budget_duration.is_none() {
            return Ok(None);
        }
        let values = created_values(request, &self.clock)?;
        let created = self
            .store
            .create(values)
            .await
            .map_err(|error| MemberRowWriteError::Budget(Box::new(error)))?;
        Ok(created.budget_id)
    }
}

fn created_values(
    request: &MemberBudgetRequest<'_>,
    clock: &BudgetResetClock<'_>,
) -> Result<BTreeMap<String, JsonData>, MemberRowWriteError> {
    let mut values = BTreeMap::new();
    values.insert(
        String::from("created_by"),
        JsonData::String(request.actor.to_owned()),
    );
    values.insert(
        String::from("updated_by"),
        JsonData::String(request.actor.to_owned()),
    );
    if let Some(amount) = request.max_budget_in_team {
        values.insert(String::from("max_budget"), amount_value(amount.0));
    }
    if let Some(models) = request.allowed_models {
        let listed = models.iter().cloned().map(JsonData::String).collect();
        values.insert(String::from("allowed_models"), JsonData::Array(listed));
    }
    if let Some(duration) = request.budget_duration {
        values.insert(
            String::from("budget_duration"),
            JsonData::String(duration.to_owned()),
        );
        values.insert(
            String::from("budget_reset_at"),
            reset_json(duration, clock)?,
        );
    }
    Ok(values)
}

// _CLONEABLE_BUDGET_FIELDS, with the override duration replacing the default's own and a fresh reset.
fn cloned_values(
    row: &BudgetRow,
    actor: &str,
    duration: &str,
    clock: &BudgetResetClock<'_>,
) -> Result<BTreeMap<String, JsonData>, MemberRowWriteError> {
    let mut values = BTreeMap::new();
    values.insert(
        String::from("created_by"),
        JsonData::String(actor.to_owned()),
    );
    values.insert(
        String::from("updated_by"),
        JsonData::String(actor.to_owned()),
    );
    if let Some(amount) = row.max_budget {
        values.insert(String::from("max_budget"), amount_value(amount));
    }
    if let Some(amount) = row.soft_budget {
        values.insert(String::from("soft_budget"), amount_value(amount));
    }
    if let Some(limit) = row.max_parallel_requests {
        values.insert(
            String::from("max_parallel_requests"),
            JsonData::Number(Number::from(limit)),
        );
    }
    if let Some(limit) = row.tpm_limit {
        values.insert(
            String::from("tpm_limit"),
            JsonData::Number(Number::from(limit)),
        );
    }
    if let Some(limit) = row.rpm_limit {
        values.insert(
            String::from("rpm_limit"),
            JsonData::Number(Number::from(limit)),
        );
    }
    if let Some(model_budget) = row.model_max_budget.clone() {
        values.insert(String::from("model_max_budget"), model_budget);
    }
    if let Some(models) = row.allowed_models.clone() {
        let listed = models.into_iter().map(JsonData::String).collect();
        values.insert(String::from("allowed_models"), JsonData::Array(listed));
    }
    values.insert(
        String::from("budget_duration"),
        JsonData::String(duration.to_owned()),
    );
    values.insert(
        String::from("budget_reset_at"),
        reset_json(duration, clock)?,
    );
    Ok(values)
}

fn reset_json(
    duration: &str,
    clock: &BudgetResetClock<'_>,
) -> Result<JsonData, MemberRowWriteError> {
    let reset = compute_budget_reset_at(duration, clock.settings, clock.now, clock.database)
        .map_err(|error| MemberRowWriteError::Budget(Box::new(error)))?;
    Ok(JsonData::String(zulu_datetime(microsecond_precision(
        reset.instant,
    ))))
}
