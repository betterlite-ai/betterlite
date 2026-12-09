use betterlite_analytics::daily_metrics::{KeyMetadata, SpendMetrics};
use serde::Serialize;

// the wire record writes the api key out, so it derives no Debug; SecretString would change LiteLLM's field type
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct KeyActivityRow {
    pub api_key: String,
    pub metrics: SpendMetrics,
    pub metadata: KeyMetadata,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct DailyActivityKeySearchResponse {
    pub api_keys: Vec<KeyActivityRow>,
}
