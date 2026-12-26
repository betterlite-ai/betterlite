use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

// The usage fields LiteLLM models; a counter it omits stays absent, and keys it doesn't model ride along untouched.
#[derive(Deserialize, Serialize)]
pub(super) struct UsageRecord {
    #[serde(default)]
    prompt_tokens: i64,
    #[serde(default)]
    completion_tokens: i64,
    #[serde(default)]
    total_tokens: i64,
    // Converse always reports both cache counters, zero when nothing was cached, while a provider that omits one keeps it absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_creation_input_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_read_input_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completion_tokens_details: Option<CompletionTokensDetails>,
    #[serde(flatten)]
    extra: JsonObject,
}

// PromptTokensDetailsWrapper: the OpenAI base counters plus the fields LiteLLM adds for its providers.
#[derive(Default, Deserialize, Serialize)]
struct PromptTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_search_requests: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    google_maps_grounding_requests: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_use_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    character_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_count: Option<i64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "rust_decimal::serde::arbitrary_precision_option"
    )]
    video_length_seconds: Option<Decimal>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "rust_decimal::serde::arbitrary_precision_option"
    )]
    audio_length_seconds: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    query_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_write_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_creation_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_creation_token_details: Option<CacheCreationDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_tokens_details: Option<CachedTokensDetails>,
    #[serde(flatten)]
    extra: JsonObject,
}

// CompletionTokensDetailsWrapper: the four OpenAI base counters plus LiteLLM's three modality counters.
#[derive(Default, Deserialize, Serialize)]
struct CompletionTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_prediction_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejected_prediction_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video_tokens: Option<i64>,
    #[serde(flatten)]
    extra: JsonObject,
}

#[derive(Default, Deserialize, Serialize)]
struct CacheCreationDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ephemeral_5m_input_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ephemeral_1h_input_tokens: Option<i64>,
    #[serde(flatten)]
    extra: JsonObject,
}

#[derive(Default, Deserialize, Serialize)]
struct CachedTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_tokens: Option<i64>,
    #[serde(flatten)]
    extra: JsonObject,
}

impl UsageRecord {
    // The typed chunk reader adds the two completion counters a Bedrock usage object can leave out.
    pub(super) fn fill_completion_details(&mut self) {
        if self.completion_tokens_details.is_none() {
            self.completion_tokens_details = Some(CompletionTokensDetails {
                accepted_prediction_tokens: None,
                audio_tokens: None,
                reasoning_tokens: Some(0),
                rejected_prediction_tokens: None,
                text_tokens: Some(self.completion_tokens),
                image_tokens: None,
                video_tokens: None,
                extra: JsonObject::new(),
            });
        }
    }
}
