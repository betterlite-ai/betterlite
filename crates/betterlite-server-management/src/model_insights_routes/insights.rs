use std::cmp::Reverse;

use betterlite_db::model_usage_reads::{
    Deployment, DeploymentUsage, ModelUsageReads, UsageSums, UsageWindow,
};
use rust_decimal::Decimal;

use super::error::ModelInsightsError;
use super::query::Metric;
use super::wire::{
    ModelInsightDailyMetric, ModelInsightDailyTotal, ModelInsightMetric, ModelInsightsResponse,
};

// MODEL_INSIGHTS_TOP_MODELS
const TOP_MODELS: usize = 10;

// get_model_insights: the deployments, then the daily rows of the top ones only, then the totals of every model per day
pub(crate) async fn respond(
    reads: &dyn ModelUsageReads,
    window: &UsageWindow,
    metric: Metric,
) -> Result<ModelInsightsResponse, ModelInsightsError> {
    let top = top_rows(reads.by_deployment(window).await?, metric)?;
    let daily = if top.is_empty() {
        Vec::new()
    } else {
        let deployments: Vec<Deployment> = top.iter().map(|row| row.deployment.clone()).collect();
        reads.daily_by_deployment(window, &deployments).await?
    };
    let dates = reads.by_date(window).await?;
    Ok(ModelInsightsResponse {
        start_date: window.start.clone(),
        end_date: window.end.clone(),
        daily: daily
            .into_iter()
            .map(ModelInsightDailyMetric::from)
            .collect(),
        daily_totals: dates
            .into_iter()
            .map(ModelInsightDailyTotal::from)
            .collect(),
        top_models: top.into_iter().map(ModelInsightMetric::from).collect(),
    })
}

// _rank_value: requests count request_count, spend counts spend, and tokens count prompt plus completion tokens
pub(crate) fn rank_value(sums: &UsageSums, metric: Metric) -> Result<Decimal, ModelInsightsError> {
    match metric {
        Metric::Requests => Ok(Decimal::from(sums.request_count)),
        Metric::Spend => Ok(sums.spend),
        Metric::Tokens => Decimal::from(sums.prompt_tokens)
            .checked_add(Decimal::from(sums.completion_tokens))
            .ok_or(ModelInsightsError::Overflow),
    }
}

// _top_model_rows: a stable sort, highest first, so equal values keep the read's order
fn top_rows(
    rows: Vec<DeploymentUsage>,
    metric: Metric,
) -> Result<Vec<DeploymentUsage>, ModelInsightsError> {
    let mut ranked = Vec::with_capacity(rows.len());
    for row in rows {
        ranked.push((rank_value(&row.sums, metric)?, row));
    }
    ranked.sort_by_key(|entry| Reverse(entry.0));
    ranked.truncate(TOP_MODELS);
    Ok(ranked.into_iter().map(|(_value, row)| row).collect())
}
