use betterlite_analytics::daily_metrics::KeyMetadata;
use rust_decimal::Decimal;
use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct KeySpendMetrics {
    #[serde(with = "rust_decimal::serde::float")]
    pub(crate) spend: Decimal,
    pub(crate) prompt_tokens: i64,
    pub(crate) completion_tokens: i64,
    pub(crate) total_tokens: i64,
    pub(crate) api_requests: i64,
    pub(crate) successful_requests: i64,
    pub(crate) failed_requests: i64,
    pub(crate) cache_read_input_tokens: i64,
    pub(crate) cache_creation_input_tokens: i64,
}

#[derive(Serialize)]
pub(crate) struct KeySpendActivityRow {
    pub(crate) api_key: String,
    pub(crate) metrics: KeySpendMetrics,
    pub(crate) metadata: KeyMetadata,
}

#[derive(Serialize)]
pub(crate) struct DailyActivityKeyPageResponse {
    pub(crate) api_keys: Vec<KeySpendActivityRow>,
    pub(crate) total_api_keys: i64,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
}

#[derive(Serialize)]
pub(crate) struct ModelTopKeysResponse {
    pub(crate) model: String,
    pub(crate) by_model_group: bool,
    pub(crate) api_keys: Vec<KeySpendActivityRow>,
}

#[derive(Serialize)]
pub(crate) struct CacheLeakageKeysResponse {
    pub(crate) api_keys: Vec<KeySpendActivityRow>,
}

// The body one report answers; untagged so the response is the report's own object and keeps its field order
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum KeyReportResponse {
    KeyPage(DailyActivityKeyPageResponse),
    ModelTopKeys(ModelTopKeysResponse),
    CacheLeakage(CacheLeakageKeysResponse),
}
