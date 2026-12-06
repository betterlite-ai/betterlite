use std::future::Future;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::compute_budget_reset_at;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::key_policy_fields::{microsecond_precision, zulu_datetime};
use crate::model_group_budget::errors::BudgetRouteError;
use crate::model_group_budget::request::AccessGroupBudgetRequest;

// the keys LiteLLM_BudgetTable lets a budget write set
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct BudgetFields {
    pub max_budget: Option<Decimal>,
    pub soft_budget: Option<Decimal>,
    pub budget_duration: Option<String>,
}

impl BudgetFields {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let no_money = self.max_budget.is_none() && self.soft_budget.is_none();
        no_money && self.budget_duration.is_none()
    }
}

// the three things handle_budget_for_entity can decide for a supplied body
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BudgetPlan {
    Link(Option<String>),
    Create(BudgetFields),
    Update {
        budget_id: String,
        fields: BudgetFields,
    },
}

// handle_budget_for_entity: a supplied id wins over fields for an unlinked group; with a linked id any supplied
// field goes through BudgetNewRequest(budget_id=existing, **_budget_data), whose duplicate budget_id keyword is the
// 500 this plan reports before the budget write.
pub fn plan_budget(
    request: &AccessGroupBudgetRequest,
    existing_budget_id: Option<&str>,
) -> Result<BudgetPlan, BudgetRouteError> {
    let fields = request.fields();
    let Some(existing) = existing_budget_id else {
        if let Some(supplied) = &request.budget_id {
            return Ok(BudgetPlan::Link(Some(supplied.clone())));
        }
        if fields.is_empty() {
            return Ok(BudgetPlan::Link(None));
        }
        return Ok(BudgetPlan::Create(fields));
    };
    if request.is_empty() {
        return Ok(BudgetPlan::Link(Some(existing.to_owned())));
    }
    if request.budget_id.is_some() {
        return Err(BudgetRouteError::DuplicateBudgetId);
    }
    Ok(BudgetPlan::Update {
        budget_id: existing.to_owned(),
        fields,
    })
}

// the injected inputs every reset time is computed from
#[derive(Clone, Copy)]
pub struct BudgetClock<'context> {
    pub now: DateTime<Utc>,
    pub reset: &'context BudgetResetSettings,
    pub database: &'context TimeZoneDatabase,
}

// get_budget_reset_time: update_budget recomputes the window only when the duration was supplied
pub fn reset_at_for(
    fields: &BudgetFields,
    clock: BudgetClock<'_>,
) -> Result<Option<String>, BudgetRouteError> {
    let Some(duration) = fields.budget_duration.as_deref() else {
        return Ok(None);
    };
    let reset = compute_budget_reset_at(duration, clock.reset, clock.now, clock.database)
        .map_err(BudgetRouteError::Reset)?;
    Ok(Some(zulu_datetime(microsecond_precision(reset.instant))))
}

// the LiteLLM_BudgetTable writes handle_budget_for_entity and update_budget perform
pub trait SharedBudgetWrites: Send + Sync {
    fn create_budget(
        &self,
        fields: &BudgetFields,
        actor: &str,
    ) -> impl Future<Output = Result<String, BudgetRouteError>> + Send;

    fn update_budget(
        &self,
        budget_id: &str,
        fields: &BudgetFields,
        reset_at: Option<&str>,
        actor: &str,
    ) -> impl Future<Output = Result<(), BudgetRouteError>> + Send;
}
