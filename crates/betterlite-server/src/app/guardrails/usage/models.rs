use std::collections::BTreeMap;

use betterlite_server_guardrails::guardrails::usage_projections::status::{
    UsageStatus, UsageTrend,
};
use rust_decimal::Decimal;
use serde::Serialize;

type Units = BTreeMap<String, i64>;
type Groups = BTreeMap<String, Units>;
type Costs = BTreeMap<String, Cost>;

#[derive(Serialize)]
#[serde(transparent)]
pub(super) struct Cost(
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")] pub(super) Option<Decimal>,
);

#[derive(Serialize)]
pub(super) struct UsageUnitsDailyPoint {
    pub(super) date: String,
    pub(super) units: Units,
    pub(super) cost: Cost,
}

#[derive(Serialize)]
pub(super) struct DailyPoint {
    pub(super) date: String,
    pub(super) passed: i64,
    pub(super) blocked: i64,
    pub(super) score: (),
}

#[derive(Serialize)]
pub(super) struct UsageDetailResponse {
    pub(super) guardrail_id: String,
    pub(super) guardrail_name: String,
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) provider: String,
    #[serde(rename = "requestsEvaluated")]
    pub(super) requests_evaluated: i64,
    #[serde(rename = "failRate")]
    pub(super) fail_rate: f64,
    #[serde(rename = "avgScore")]
    pub(super) avg_score: (),
    #[serde(rename = "avgLatency")]
    pub(super) avg_latency: (),
    pub(super) status: UsageStatus,
    pub(super) trend: UsageTrend,
    pub(super) description: Option<String>,
    pub(super) time_series: Vec<DailyPoint>,
    pub(super) usage_units: Units,
    pub(super) usage_units_daily: Vec<UsageUnitsDailyPoint>,
    pub(super) usage_units_by_team: Groups,
    pub(super) usage_units_by_key: Groups,
    pub(super) cost: Cost,
    pub(super) cost_by_unit: Costs,
    pub(super) cost_by_team: Costs,
    pub(super) cost_by_key: Costs,
    pub(super) untracked_usage_units: Units,
    pub(super) untracked_usage_units_by_team: Groups,
    pub(super) untracked_usage_units_by_key: Groups,
}

#[derive(Serialize)]
pub(super) struct UsageLogEntry {
    pub(super) id: String,
    pub(super) timestamp: String,
    pub(super) action: &'static str,
    pub(super) score: Option<f64>,
    pub(super) latency_ms: Option<f64>,
    pub(super) model: String,
    pub(super) input_snippet: Option<String>,
    pub(super) output_snippet: Option<String>,
    pub(super) reason: Option<String>,
}

#[derive(Serialize)]
pub(super) struct UsageLogsResponse {
    pub(super) logs: Vec<UsageLogEntry>,
    pub(super) total: i64,
    pub(super) page: i64,
    pub(super) page_size: i64,
}
