use std::collections::BTreeMap;
use std::convert::Infallible;

use axum::http::StatusCode;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_server_base::management_guards::amounts::Amount as LimitAmount;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use betterlite_server_management::key_patch_fields::soft_budget::validate_budget;
use betterlite_server_management::model_group_budget::budget::{
    BudgetClock, BudgetFields, reset_at_for,
};
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use chrono::{DateTime, NaiveDateTime, Utc};
use deadpool_postgres::Transaction;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::stores::deadline::{begin_write, within_deadline};

const INSERT_BUDGET: &str = "INSERT INTO \"LiteLLM_BudgetTable\" \
    (\"budget_id\", \"max_budget\", \"budget_duration\", \"budget_reset_at\", \"created_by\", \"updated_by\") \
    VALUES ($1, $2::text::double precision, $3, $4::text::timestamp, $5, $5)";
const BUDGET_ROW_MISSING: &str = "the matched budget row is missing";

pub(super) struct BudgetRows<'state> {
    pub(super) database: &'state DatabaseHandle,
    pub(super) reset: &'state BudgetResetSettings,
    pub(super) zones: &'state TimeZoneDatabase,
    pub(super) now: DateTime<Utc>,
    pub(super) actor: &'state str,
    pub(super) deadline_seconds: f64,
}

pub(super) enum BudgetChange<'state> {
    Create(&'state str, Decimal, Option<String>),
    Update(&'state str, Option<Decimal>),
}

enum BudgetRowWrite {
    Create {
        max_budget: Decimal,
        budget_duration: Option<String>,
        reset_at: Option<String>,
    },
    Update(Option<Decimal>),
}

struct BudgetRowQuery<'write> {
    budget_id: &'write str,
    budget_text: Option<String>,
    actor: &'write str,
    updated_at: NaiveDateTime,
    write: BudgetRowWrite,
}

impl BudgetRows<'_> {
    pub(super) async fn apply(&self, change: BudgetChange<'_>) -> Result<(), PortError> {
        match change {
            BudgetChange::Create(budget_id, max_budget, budget_duration) => {
                let clock = BudgetClock {
                    now: self.now,
                    reset: self.reset,
                    database: self.zones,
                };
                validate_amount(Some(max_budget))?;
                validate_duration(budget_duration.as_deref(), &clock)?;
                let fields = BudgetFields {
                    max_budget: Some(max_budget),
                    soft_budget: None,
                    budget_duration,
                };
                let reset_at = reset_at_for(&fields, clock).map_err(PortError::from_error)?;
                self.submit(
                    budget_id,
                    BudgetRowWrite::Create {
                        max_budget,
                        budget_duration: fields.budget_duration,
                        reset_at,
                    },
                )
                .await
            }
            BudgetChange::Update(budget_id, max_budget) => {
                validate_amount(max_budget)?;
                self.submit(budget_id, BudgetRowWrite::Update(max_budget))
                    .await
            }
        }
    }

    async fn submit(&self, budget_id: &str, write: BudgetRowWrite) -> Result<(), PortError> {
        let budget_text = match &write {
            BudgetRowWrite::Create { max_budget, .. } => Some(max_budget.normalize().to_string()),
            BudgetRowWrite::Update(max_budget) => {
                max_budget.map(|amount| amount.normalize().to_string())
            }
        };
        let query = BudgetRowQuery {
            budget_id,
            budget_text,
            actor: self.actor,
            updated_at: self.now.naive_utc(),
            write,
        };
        let operation = "team budget submit";
        let store = self.database.store.as_ref();
        within_deadline(operation, self.deadline_seconds, async {
            let mut client = store.session().await.map_err(PortError::from_error)?;
            let transaction = begin_write(&mut client, operation, self.deadline_seconds).await?;
            write_budget_query(&transaction, query).await?;
            transaction
                .commit()
                .await
                .map_err(backend::<Infallible>)
                .map_err(PortError::from_error)
        })
        .await
        .map_err(PortError::from_error)?
    }
}

async fn write_budget_query(
    transaction: &Transaction<'_>,
    query: BudgetRowQuery<'_>,
) -> Result<(), PortError> {
    let BudgetRowQuery {
        budget_id,
        budget_text,
        actor,
        updated_at,
        write,
    } = query;
    match write {
        BudgetRowWrite::Create {
            budget_duration,
            reset_at,
            ..
        } => {
            transaction
                .execute(
                    INSERT_BUDGET,
                    &[
                        &budget_id,
                        &budget_text,
                        &budget_duration,
                        &reset_at,
                        &actor,
                    ],
                )
                .await
                .map_err(backend::<Infallible>)
                .map_err(PortError::from_error)?;
        }
        BudgetRowWrite::Update(_) => {
            let changed = transaction
                .execute(
                    "UPDATE \"LiteLLM_BudgetTable\" SET \"max_budget\" = $2::text::double precision, \"updated_by\" = $3, \"updated_at\" = $4 WHERE \"budget_id\" = $1",
                    &[&budget_id, &budget_text, &actor, &updated_at],
                )
                .await
                .map_err(backend::<Infallible>)
                .map_err(PortError::from_error)?;
            ensure_budget_row_changed(changed)?;
        }
    }
    Ok(())
}

fn ensure_budget_row_changed(changed: u64) -> Result<(), PortError> {
    if changed == 0 {
        return Err(PortError::new(BUDGET_ROW_MISSING));
    }
    Ok(())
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

pub(super) fn existing_budget_id(metadata: Option<&BTreeMap<String, JsonData>>) -> Option<&str> {
    let stored = metadata?;
    match stored.get(TEAM_MEMBER_BUDGET_ID) {
        Some(JsonData::String(budget_id)) => Some(budget_id.as_str()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}
