use betterlite_analytics::daily_metrics::{KeyMetadata, SpendMetrics};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyActivityRow {
    pub api_key: String,
    pub metrics: SpendMetrics,
    pub metadata: KeyMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DailyActivityKeySearchResponse {
    pub api_keys: Vec<KeyActivityRow>,
}
