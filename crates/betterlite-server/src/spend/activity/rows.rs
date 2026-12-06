use betterlite_models::capture_rate::format::serialize_money;
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

// one date_trunc('day') group of the spend logs: the row count and the summed tokens
#[derive(Clone, Debug)]
pub struct ActivityRow {
    pub date: NaiveDateTime,
    pub api_requests: i64,
    pub total_tokens: i64,
}

// the same group with its model_group, which the spend log leaves nullable
#[derive(Clone, Debug)]
pub struct ModelActivityRow {
    pub model_group: Option<String>,
    pub date: NaiveDateTime,
    pub api_requests: i64,
    pub total_tokens: i64,
}

// one deployment's spend in the window, read as text so the sum stays a Decimal
#[derive(Clone, Debug)]
pub struct ProviderSpendRow {
    pub model_id: String,
    pub spend: Decimal,
}

// _ActivityRow as Python renders it, with the date already a %b %d label
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DailyActivity {
    pub date: String,
    pub api_requests: i64,
    pub total_tokens: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ActivityReport {
    pub daily_data: Vec<DailyActivity>,
    pub sum_api_requests: i64,
    pub sum_total_tokens: i64,
}

// a model activity row keeps the grouping column LiteLLM's query returns with every daily bucket
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelDailyActivity {
    pub model_group: Option<String>,
    pub date: String,
    pub api_requests: i64,
    pub total_tokens: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelReport {
    pub model: Option<String>,
    pub daily_data: Vec<ModelDailyActivity>,
    pub sum_api_requests: i64,
    pub sum_total_tokens: i64,
}

// the provider report's one entry per provider, in the order the rows first named it
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProviderSpend {
    pub provider: String,
    #[serde(
        serialize_with = "serialize_money",
        deserialize_with = "rust_decimal::serde::arbitrary_precision::deserialize"
    )]
    pub spend: Decimal,
}

// get_global_activity answers [] when the query returns None and the empty aggregate when it returns no rows
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum ActivityBody {
    Empty(Vec<ActivityReport>),
    Report(ActivityReport),
}
