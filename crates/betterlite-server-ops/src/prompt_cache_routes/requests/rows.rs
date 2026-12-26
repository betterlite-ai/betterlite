use super::query::date::datetime;
use crate::prompt_cache_routes::error::RouteError;
use betterlite_models::{
    model_registration::JsonObject,
    savings_evidence::{
        billed_at::BilledAt,
        cache_extraction::{UsageObject, extract_cache_creation_tokens, extract_cache_read_tokens},
        injection::marks_gateway_injection,
        metadata::Metadata,
        snapshot::CostBreakdown,
        usage::RawUsageObject,
    },
    savings_pricing::{
        caching::{PromptCachingForRequest, caching_savings_for_request},
        context::SavingsPricingContext,
        usage::request_usage,
    },
    tiered_pricing::Scalar,
};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub(super) struct Row {
    request_id: String,
    start_time: String,
    end_time: String,
    model: String,
    model_id: Option<String>,
    custom_llm_provider: Option<String>,
    spend: Decimal,
    usage_object: Option<LoggedObject>,
    cost_breakdown: Option<LoggedObject>,
    gateway_marker: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LoggedObject {
    Object(JsonObject),
    Text(String),
}

#[derive(Debug, Serialize)]
pub struct PromptCachingRequest {
    pub request_id: String,
    pub start_time: DateTime<Utc>,
    pub model: String,
    pub gateway_injected: bool,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    pub spend: Decimal,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    pub net_savings: Option<Decimal>,
}

pub(super) async fn map_row<C>(
    row: Row,
    pricing: &C,
    zones: &TimeZoneDatabase,
) -> Result<PromptCachingRequest, RouteError>
where
    C: SavingsPricingContext,
{
    let usage_text = json_text(row.usage_object.as_ref())?;
    let counts = usage_text
        .as_deref()
        .map(serde_json::from_str::<UsageObject>)
        .transpose()?;
    let net_savings = savings(&row, usage_text.as_deref(), pricing, zones).await?;
    let metadata = Metadata {
        litellm_gateway_injected_cache: row.gateway_marker.map(Scalar::Text),
        compression_savings: None,
        guardrail_information: None,
        autorouter_savings_estimate: None,
        autorouter_savings: None,
    };
    Ok(PromptCachingRequest {
        request_id: row.request_id,
        start_time: datetime(Some(&row.start_time), "start_time")?,
        model: row.model,
        gateway_injected: marks_gateway_injection(Some(&metadata), row.model_id.as_deref()),
        cache_read_tokens: extract_cache_read_tokens(counts.as_ref())?,
        cache_creation_tokens: extract_cache_creation_tokens(counts.as_ref())?,
        spend: row.spend,
        net_savings,
    })
}

fn json_text(value: Option<&LoggedObject>) -> Result<Option<String>, serde_json::Error> {
    match value {
        Some(LoggedObject::Object(fields)) => serde_json::to_string(&fields).map(Some),
        Some(LoggedObject::Text(text)) => Ok(Some(text.clone())),
        None => Ok(None),
    }
}

async fn savings<C>(
    row: &Row,
    usage_text: Option<&str>,
    pricing: &C,
    zones: &TimeZoneDatabase,
) -> Result<Option<Decimal>, RouteError>
where
    C: SavingsPricingContext,
{
    let usage = usage_text.and_then(|text| serde_json::from_str::<RawUsageObject>(text).ok());
    let billed = request_usage(usage.as_ref());
    let breakdown_text = json_text(row.cost_breakdown.as_ref())?;
    let breakdown = breakdown_text
        .as_deref()
        .map(serde_json::from_str::<CostBreakdown>)
        .transpose()?;
    let end_time = datetime(Some(&row.end_time), "end_time")?;
    let input = PromptCachingForRequest {
        model: Some(&row.model),
        custom_llm_provider: row.custom_llm_provider.as_deref(),
        usage: billed.as_ref(),
        model_id: row.model_id.as_deref(),
        cost_breakdown: breakdown.as_ref(),
        billed_at: &BilledAt::Timestamp(end_time),
        fallback_moment: end_time,
        database: zones,
    };
    Ok(caching_savings_for_request(pricing, &input).await)
}
