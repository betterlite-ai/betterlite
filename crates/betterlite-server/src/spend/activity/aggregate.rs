use betterlite_router::model_catalog_lookup::error::LookupError;
use chrono::NaiveDateTime;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::deployments::DeploymentProviders;
use super::rows::{
    ActivityReport, ActivityRow, DailyActivity, ModelActivityRow, ModelDailyActivity, ModelReport,
    ProviderSpend, ProviderSpendRow,
};

const TOP_MODELS: usize = 10;

#[derive(Debug, thiserror::Error)]
pub(super) enum AggregateError {
    #[error("summing the activity request counts overflowed i64's range")]
    RequestOverflow,
    #[error("summing the activity total tokens overflowed i64's range")]
    TokenOverflow,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProviderSpendError {
    #[error(transparent)]
    Lookup(#[from] LookupError),
    #[error("summing the provider spend overflowed Decimal's range")]
    SpendOverflow,
}

// two letter English month and zero padded day, which sorted as text puts February before January
fn label(date: NaiveDateTime) -> String {
    date.format("%b %d").to_string()
}

pub(super) fn activity_report(rows: &[ActivityRow]) -> Result<ActivityReport, AggregateError> {
    let mut daily_data: Vec<DailyActivity> = rows
        .iter()
        .map(|row| DailyActivity {
            date: label(row.date),
            api_requests: row.api_requests,
            total_tokens: row.total_tokens,
        })
        .collect();
    daily_data.sort_by(|left, right| left.date.cmp(&right.date));
    let mut sum_api_requests: i64 = 0;
    let mut sum_total_tokens: i64 = 0;
    for row in rows {
        sum_api_requests = sum_api_requests
            .checked_add(row.api_requests)
            .ok_or(AggregateError::RequestOverflow)?;
        sum_total_tokens = sum_total_tokens
            .checked_add(row.total_tokens)
            .ok_or(AggregateError::TokenOverflow)?;
    }
    Ok(ActivityReport {
        daily_data,
        sum_api_requests,
        sum_total_tokens,
    })
}

// the dict is insertion ordered, so a tie in the stable descending sort keeps the group that appeared first
pub(super) fn model_reports(rows: &[ModelActivityRow]) -> Result<Vec<ModelReport>, AggregateError> {
    let mut models: IndexMap<Option<String>, ModelReport> = IndexMap::new();
    for row in rows {
        let report = models
            .entry(row.model_group.clone())
            .or_insert_with(|| ModelReport {
                model: row.model_group.clone(),
                daily_data: Vec::new(),
                sum_api_requests: 0,
                sum_total_tokens: 0,
            });
        report.daily_data.push(ModelDailyActivity {
            model_group: row.model_group.clone(),
            date: label(row.date),
            api_requests: row.api_requests,
            total_tokens: row.total_tokens,
        });
        report.sum_api_requests = report
            .sum_api_requests
            .checked_add(row.api_requests)
            .ok_or(AggregateError::RequestOverflow)?;
        report.sum_total_tokens = report
            .sum_total_tokens
            .checked_add(row.total_tokens)
            .ok_or(AggregateError::TokenOverflow)?;
    }
    let mut ranked: Vec<ModelReport> = models.into_values().collect();
    ranked.sort_by(|left, right| right.sum_api_requests.cmp(&left.sum_api_requests));
    ranked.truncate(TOP_MODELS);
    for report in &mut ranked {
        report
            .daily_data
            .sort_by(|left, right| left.date.cmp(&right.date));
    }
    Ok(ranked)
}

// defaultdict(int) keeps the first contribution order; a lookup failure is the caught handler error, a miss contributes nothing
pub(super) fn provider_spending(
    rows: &[ProviderSpendRow],
    providers: Option<&dyn DeploymentProviders>,
) -> Result<Vec<ProviderSpend>, ProviderSpendError> {
    let Some(providers) = providers else {
        return Ok(Vec::new());
    };
    let mut totals: IndexMap<String, Decimal> = IndexMap::new();
    for row in rows {
        let Some(provider) = providers.provider_for(&row.model_id)? else {
            continue;
        };
        let total = totals.entry(provider).or_insert(Decimal::ZERO);
        *total = total
            .checked_add(row.spend)
            .ok_or(ProviderSpendError::SpendOverflow)?;
    }
    Ok(totals
        .into_iter()
        .map(|(provider, spend)| ProviderSpend { provider, spend })
        .collect())
}
