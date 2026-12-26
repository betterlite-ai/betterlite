use betterlite_db::model_usage_reads::{
    DailyDeploymentUsage, DateUsage, DeploymentUsage, UsageSums,
};
use rust_decimal::Decimal;
use serde::Serialize;

// The records of litellm/types/model_insights.py in the field order pydantic prints; LiteLLM's float fields print as JSON floats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInsightMetric {
    pub model_group: String,
    pub model: String,
    pub provider: String,
    #[serde(flatten)]
    pub totals: ModelInsightTotals,
    pub successful_requests: i64,
    pub failed_requests: i64,
}

// A pydantic subclass prints its parent's fields first, so date comes last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInsightDailyMetric {
    #[serde(flatten)]
    pub metric: ModelInsightMetric,
    pub date: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInsightDailyTotal {
    pub date: String,
    #[serde(flatten)]
    pub totals: ModelInsightTotals,
}

// The four fields both metric records print in the same order, flattened into each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInsightTotals {
    #[serde(serialize_with = "rust_decimal::serde::float::serialize")]
    pub spend: Decimal,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub requests: i64,
}

// ModelInsightTask's three fields first, then the summary's own four.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInsightTaskSummary {
    pub task_type: String,
    pub label: &'static str,
    pub category: &'static str,
    #[serde(serialize_with = "rust_decimal::serde::float::serialize")]
    pub value: Decimal,
    #[serde(serialize_with = "rust_decimal::serde::float::serialize")]
    pub share: Decimal,
    pub leader: String,
    pub provider: String,
}

// daily_totals is a tuple in LiteLLM, which prints as a JSON list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInsightsResponse {
    pub start_date: String,
    pub end_date: String,
    pub daily: Vec<ModelInsightDailyMetric>,
    pub daily_totals: Vec<ModelInsightDailyTotal>,
    pub top_models: Vec<ModelInsightMetric>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInsightTasksResponse {
    pub start_date: String,
    pub end_date: String,
    pub tasks: Vec<ModelInsightTaskSummary>,
}

// _metric: provider is custom_llm_provider and requests is request_count
impl From<DeploymentUsage> for ModelInsightMetric {
    fn from(usage: DeploymentUsage) -> Self {
        Self {
            model_group: usage.deployment.model_group,
            model: usage.deployment.model,
            provider: usage.deployment.custom_llm_provider,
            totals: ModelInsightTotals::from(usage.sums),
            successful_requests: usage.sums.successful_requests,
            failed_requests: usage.sums.failed_requests,
        }
    }
}

impl From<DailyDeploymentUsage> for ModelInsightDailyMetric {
    fn from(row: DailyDeploymentUsage) -> Self {
        Self {
            metric: ModelInsightMetric::from(row.usage),
            date: row.date,
        }
    }
}

impl From<DateUsage> for ModelInsightDailyTotal {
    fn from(row: DateUsage) -> Self {
        Self {
            date: row.date,
            totals: ModelInsightTotals::from(row.sums),
        }
    }
}

// _daily_total and _metric keep the spend, the two token counts and request_count as requests
impl From<UsageSums> for ModelInsightTotals {
    fn from(sums: UsageSums) -> Self {
        Self {
            spend: sums.spend,
            prompt_tokens: sums.prompt_tokens,
            completion_tokens: sums.completion_tokens,
            requests: sums.request_count,
        }
    }
}
