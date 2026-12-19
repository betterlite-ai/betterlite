use betterlite_analytics::daily_metrics::{DailySpendPage, KeyMetricWithMetadata, SpendMetrics};

use crate::daily_activity_common::KeyActivityRow;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum MetricsError {
    #[error("metrics sum overflowed")]
    Overflow,
}

macro_rules! add_fields {
    ($total:ident, $metric:ident, $($field:ident),+ $(,)?) => {
        $(
            $total.$field = $total.$field.checked_add($metric.$field).ok_or(MetricsError::Overflow)?;
        )+
    };
}

// _sum_metrics: every SpendMetrics field added in declaration order, from zero, so the float sums match Python's sum
pub(super) fn sum_metrics(metrics: &[&SpendMetrics]) -> Result<SpendMetrics, MetricsError> {
    let mut total = SpendMetrics::default();
    for metric in metrics {
        add_fields!(
            total,
            metric,
            spend,
            flat_cost,
            prompt_tokens,
            completion_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
            compression_saved_tokens,
            compression_savings_spend,
            prompt_caching_savings_spend,
            gateway_caching_savings,
            autorouter_savings_spend,
            total_tokens,
            successful_requests,
            failed_requests,
            api_requests,
            total_response_time_ms,
            timed_requests
        );
    }
    Ok(total)
}

// _fold_key_metrics: the metrics of every day whose breakdown holds the key, and the metadata of the first such day
pub(super) fn fold_key_metrics(
    api_key: &str,
    page: &DailySpendPage,
) -> Result<Option<KeyActivityRow>, MetricsError> {
    let held: Vec<&KeyMetricWithMetadata> = page
        .results
        .iter()
        .filter_map(|day| day.breakdown.api_keys.get(api_key))
        .collect();
    let Some(first) = held.first() else {
        return Ok(None);
    };
    let metrics: Vec<&SpendMetrics> = held.iter().map(|entry| &entry.metrics).collect();
    Ok(Some(KeyActivityRow {
        api_key: api_key.to_owned(),
        metrics: sum_metrics(&metrics)?,
        metadata: first.metadata.clone(),
    }))
}

// _search_rows: the found keys in order, with a key no day holds dropped
pub(super) fn search_rows(
    keys: &[String],
    page: &DailySpendPage,
) -> Result<Vec<KeyActivityRow>, MetricsError> {
    let mut rows = Vec::new();
    for key in keys {
        if let Some(row) = fold_key_metrics(key, page)? {
            rows.push(row);
        }
    }
    Ok(rows)
}
