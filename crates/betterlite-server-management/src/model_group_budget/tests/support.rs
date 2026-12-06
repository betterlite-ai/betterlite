use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::model_group_budget::budget::{BudgetClock, BudgetFields};
use crate::model_group_budget::testing::cache::RecordingCache;
use crate::model_group_budget::testing::database::{Failures, ScriptedDatabase};
use crate::model_group_budget::testing::effects::LinkState;
use crate::model_group_data::types::{BudgetRow, DeploymentRow};

pub(super) const GROUP: &str = "production-models";
pub(super) const BUDGET_KEY: &str = "model_access_group:production-models";
pub(super) const REGISTRY_KEY: &str = "model_access_group_registry";

pub(super) fn now() -> DateTime<Utc> {
    let parsed = DateTime::parse_from_rfc3339("2026-05-01T00:00:00Z").expect("the fixture instant");
    parsed.with_timezone(&Utc)
}

pub(super) fn decimal(value: i64) -> Decimal {
    Decimal::from(value)
}

pub(super) struct Fixture {
    pub database: ScriptedDatabase,
    pub cache: RecordingCache,
    pub settings: BudgetResetSettings,
    pub timezones: TimeZoneDatabase,
}

impl Fixture {
    pub(super) fn new(
        deployments: Vec<DeploymentRow>,
        budgets: Vec<BudgetRow>,
        links: Vec<LinkState>,
        failures: Failures,
    ) -> Self {
        Self {
            database: ScriptedDatabase::new(deployments, budgets, links, failures),
            cache: RecordingCache::default(),
            settings: BudgetResetSettings::default(),
            timezones: TimeZoneDatabase::from_env(),
        }
    }

    pub(super) fn clock(&self) -> BudgetClock<'_> {
        BudgetClock {
            now: now(),
            reset: &self.settings,
            database: &self.timezones,
        }
    }
}

pub(super) fn tagged(model_id: &str, model_name: &str, groups: &[&str]) -> DeploymentRow {
    let mut model_info = JsonObject::new();
    let listed = groups
        .iter()
        .map(|group| Json::Text((*group).to_owned()))
        .collect();
    model_info.insert("access_groups".to_owned(), Json::List(listed));
    DeploymentRow {
        model_id: model_id.to_owned(),
        model_name: model_name.to_owned(),
        model_info: Some(Json::Object(model_info)),
    }
}

pub(super) fn deployments() -> Vec<DeploymentRow> {
    vec![
        tagged("d1", "gpt-4o", &[GROUP]),
        tagged("d2", "claude", &[GROUP]),
    ]
}

pub(super) fn budget_row(budget_id: &str, max_budget: Option<Decimal>) -> BudgetRow {
    BudgetRow {
        budget_id: budget_id.to_owned(),
        max_budget,
        soft_budget: None,
        budget_duration: None,
        budget_reset_at: None,
    }
}

pub(super) fn link(access_group: &str, budget_id: Option<&str>, spend: i64) -> LinkState {
    LinkState {
        access_group_name: access_group.to_owned(),
        spend: decimal(spend),
        budget_id: budget_id.map(str::to_owned),
        created_by: Some("seed".to_owned()),
        updated_by: Some("seed".to_owned()),
    }
}

pub(super) fn fields(
    max_budget: Option<Decimal>,
    soft_budget: Option<Decimal>,
    budget_duration: Option<&str>,
) -> BudgetFields {
    BudgetFields {
        max_budget,
        soft_budget,
        budget_duration: budget_duration.map(str::to_owned),
    }
}

pub(super) fn reset_timestamp(text: &str) -> Timestamp {
    Timestamp::Aware(DateTime::parse_from_rfc3339(text).expect("the expected reset timestamp"))
}
