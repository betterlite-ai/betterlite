use std::collections::BTreeMap;
use std::str::FromStr as _;

use axum::http::StatusCode;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::table::RowWrite;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use betterlite_server_base::management_guards::amounts::Amount as LimitAmount;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use betterlite_server_management::key_patch_fields::soft_budget::validate_budget;
use betterlite_server_management::model_group_budget::budget::{
    BudgetClock, BudgetFields, reset_at_for,
};
use betterlite_server_management::team_fields::tables::budget_table;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::stores::deadline::within_deadline;

const BUDGET_ROW_MISSING: &str = "the matched budget row is missing";

pub(super) struct BudgetRows<'state> {
    pub(super) database: &'state DatabaseHandle,
    pub(super) reset: &'state BudgetResetSettings,
    pub(super) zones: &'state TimeZoneDatabase,
    pub(super) now: DateTime<Utc>,
    pub(super) deadline_seconds: f64,
}

impl BudgetRows<'_> {
    pub(super) async fn create(
        &self,
        budget_id: &str,
        max_budget: Decimal,
        budget_duration: Option<&str>,
    ) -> Result<(), PortError> {
        let clock = BudgetClock {
            now: self.now,
            reset: self.reset,
            database: self.zones,
        };
        validate_amount(Some(max_budget))?;
        validate_duration(budget_duration, &clock)?;
        let fields = BudgetFields {
            max_budget: Some(max_budget),
            soft_budget: None,
            budget_duration: budget_duration.map(str::to_owned),
        };
        let reset_at = reset_at_for(&fields, clock).map_err(PortError::from_error)?;
        let row = create_row(budget_id, max_budget, budget_duration, reset_at)?;
        self.submit(None, row).await
    }

    pub(super) async fn update(
        &self,
        budget_id: &str,
        max_budget: Option<Decimal>,
    ) -> Result<(), PortError> {
        validate_amount(max_budget)?;
        let amount = match max_budget {
            Some(value) => money(value)?,
            None => JsonData::Null,
        };
        let mut row = BTreeMap::new();
        row.insert(String::from("max_budget"), amount);
        row.insert(
            String::from("updated_by"),
            JsonData::String(LITELLM_PROXY_ADMIN_NAME.to_owned()),
        );
        self.submit(Some(budget_id.to_owned()), row).await
    }

    async fn submit(
        &self,
        target: Option<String>,
        row: BTreeMap<String, JsonData>,
    ) -> Result<(), PortError> {
        let database = self.database.clone();
        let deadline_seconds = self.deadline_seconds;
        within_deadline("team budget submit", deadline_seconds, async move {
            let table = budget_table(Some(database.client()))
                .table()
                .map_err(PortError::from_error)?;
            match target {
                None => {
                    table
                        .create(RowWrite(row))
                        .await
                        .map_err(PortError::from_error)?;
                    Ok(())
                }
                Some(budget_id) => {
                    let updated = table
                        .update(RowWrite(row), budget_id)
                        .await
                        .map_err(PortError::from_error)?;
                    match updated {
                        Some(_row) => Ok(()),
                        None => Err(PortError::new(BUDGET_ROW_MISSING)),
                    }
                }
            }
        })
        .await
        .map_err(PortError::from_error)?
    }
}

fn create_row(
    budget_id: &str,
    max_budget: Decimal,
    budget_duration: Option<&str>,
    reset_at: Option<String>,
) -> Result<BTreeMap<String, JsonData>, PortError> {
    let mut row = BTreeMap::new();
    row.insert(
        String::from("budget_id"),
        JsonData::String(budget_id.to_owned()),
    );
    row.insert(String::from("max_budget"), money(max_budget)?);
    if let Some(duration) = budget_duration {
        row.insert(
            String::from("budget_duration"),
            JsonData::String(duration.to_owned()),
        );
    }
    if let Some(reset) = reset_at {
        row.insert(String::from("budget_reset_at"), JsonData::String(reset));
    }
    row.insert(
        String::from("created_by"),
        JsonData::String(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    );
    row.insert(
        String::from("updated_by"),
        JsonData::String(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    );
    Ok(row)
}

fn validate_amount(max_budget: Option<Decimal>) -> Result<(), PortError> {
    validate_budget("team_member_budget", max_budget.map(LimitAmount::Finite))
        .map_err(PortError::from_error)
}

fn validate_duration(duration: Option<&str>, clock: &BudgetClock<'_>) -> Result<(), PortError> {
    let clocks = ResetClocks {
        reset_now: clock.now,
        calendar_now: clock.now,
        calendar_timezone: None,
    };
    validate_budget_duration(
        duration,
        StatusCode::BAD_REQUEST,
        clock.reset,
        clocks,
        clock.database,
    )
    .map_err(PortError::from_error)
}

fn money(value: Decimal) -> Result<JsonData, PortError> {
    let text = value.normalize().to_string();
    let number = Number::from_str(&text)
        .map_err(|_error| PortError::new("the budget amount cannot be stored"))?;
    Ok(JsonData::Number(number))
}
