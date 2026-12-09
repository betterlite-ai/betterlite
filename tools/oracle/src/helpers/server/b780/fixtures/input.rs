use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use serde::Deserialize;

// One reset_key_spend_fn call as the route receives it: the path target, the raw body, the caller and the stored row.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) key: String,
    pub(crate) body: BTreeMap<String, JsonData>,
    pub(crate) caller: Caller,
    pub(crate) record: Option<Record>,
    pub(crate) team: Option<Team>,
    pub(crate) now: String,
    #[serde(default = "database_default")]
    pub(crate) database: bool,
    #[serde(default)]
    pub(crate) fail_find: bool,
    #[serde(default)]
    pub(crate) fail_spend: bool,
    #[serde(default)]
    pub(crate) fail_windows: bool,
    #[serde(default)]
    pub(crate) fail_redis: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Caller {
    pub(crate) user_id: Option<String>,
    pub(crate) user_role: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Team {
    pub(crate) team_id: String,
    pub(crate) admins: Vec<String>,
}

// The columns the reset reads off the key row, in the JSON a Json column hands back.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub(crate) spend: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub(crate) max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub(crate) budget_max_budget: Option<Decimal>,
    #[serde(default)]
    pub(crate) budget_limits: Option<JsonData>,
    #[serde(default)]
    pub(crate) team_id: Option<String>,
}

const fn database_default() -> bool {
    true
}
