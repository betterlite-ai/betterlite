use async_trait::async_trait;
use betterlite_cache::embedding::response::EmbeddingResponse as StoredEmbeddings;
use betterlite_cache::embedding_merge::cached::{CacheHitServices, CompleteHit};
use betterlite_cache::embedding_merge::combine::merge_with_api_result;
use betterlite_cache::embedding_merge::response::{
    ApiEmbeddingResponse, CachedEmbeddingResponse, Embedding,
};
use betterlite_cache::embedding_merge::usage::Usage;
use betterlite_cache::types::embedding::EmbeddingPayload;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::operation::embedding::{WireResponse, provider_index};
use betterlite_openai::embedding::{
    EmbeddingRecord, EmbeddingResponse, EmbeddingUsage, EmbeddingVector, PromptTokensDetails,
    ResponseRow, SimilarityScore,
};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter as _;
use betterlite_tokenizer::count::error::CountError;
use chrono::{DateTime, Utc};

use super::ResponseCacheError;

const EMBEDDING_OBJECT: &str = "embedding";
const LIST_OBJECT: &str = "list";

// B4303's gateway services: B196's response-token count for a cached input stored without prompt_tokens
pub(crate) struct EmbeddingHits<'counter> {
    pub(crate) counter: &'counter CollectedCounter,
    pub(crate) model: &'counter str,
}

#[async_trait]
impl CacheHitServices for EmbeddingHits<'_> {
    type Error = CountError;

    async fn count_response_tokens(&self, text: &str) -> Result<i64, CountError> {
        self.counter.count_response_text(self.model, text).await
    }

    // the embeddings route logs a complete hit itself on the request's logging state, so the merge runs no callbacks
    fn log_complete_hit(&self, _hit: &CompleteHit<'_>) -> Result<(), CountError> {
        Ok(())
    }
}

// the provider answer as the cache pipeline writes it, one entry per input
pub(crate) fn stored_embeddings(
    response: &EmbeddingResponse,
) -> Result<CacheableResult, ResponseCacheError> {
    let stored = serde_json::to_value(WireResponse::from(response))
        .and_then(serde_json::from_value::<StoredEmbeddings>)?;
    Ok(CacheableResult::Embedding(stored))
}

// _combine_cached_embedding_response_with_api_result: the fresh embeddings fill the cached batch's gaps in input order
pub(crate) fn merged_answer(
    cached: CachedEmbeddingResponse,
    fresh: &EmbeddingResponse,
    started: DateTime<Utc>,
) -> Result<EmbeddingResponse, ResponseCacheError> {
    let mut data = Vec::with_capacity(fresh.data.len());
    for record in &fresh.data {
        data.push(Embedding {
            embedding: payload(&record.embedding),
            index: i64::try_from(provider_index(record))?,
        });
    }
    let counts = &fresh.usage;
    let api = ApiEmbeddingResponse {
        data,
        usage: Some(Usage {
            prompt_tokens: i64::from(counts.prompt_tokens),
            completion_tokens: i64::from(counts.completion_tokens),
            total_tokens: i64::from(counts.total_tokens),
            prompt_tokens_details: serde_json::to_value(&counts.prompt_tokens_details)
                .and_then(serde_json::from_value)?,
        }),
    };
    let Some(merged) = merge_with_api_result(Some(cached), &api, started, Utc::now())? else {
        return Ok(fresh.clone());
    };
    let model = merged.model.or_else(|| Some(fresh.model.clone()));
    client_answer(model, merged.data, &merged.usage)
}

fn payload(vector: &EmbeddingVector) -> EmbeddingPayload {
    match vector {
        EmbeddingVector::Floats(values) => EmbeddingPayload::Vector(values.clone()),
        EmbeddingVector::Base64(text) => EmbeddingPayload::Text(text.clone()),
        EmbeddingVector::Score(score) => EmbeddingPayload::Score(score.value.clone()),
    }
}

// EmbeddingResponse as the route answers it: a list object, one embedding object per input, the summed usage
pub(crate) fn client_answer(
    model: Option<String>,
    data: Vec<Embedding>,
    usage: &Usage,
) -> Result<EmbeddingResponse, ResponseCacheError> {
    let mut records = Vec::with_capacity(data.len());
    for item in data {
        let embedding = match item.embedding {
            EmbeddingPayload::Vector(values) => EmbeddingVector::Floats(values),
            EmbeddingPayload::Text(text) => EmbeddingVector::Base64(text),
            EmbeddingPayload::Score(value) => EmbeddingVector::Score(SimilarityScore {
                value,
                provider_index: None,
            }),
        };
        records.push(EmbeddingRecord::try_from(ResponseRow {
            object: EMBEDDING_OBJECT.to_owned(),
            embedding,
            index: u64::try_from(item.index)?,
        })?);
    }
    let prompt_tokens_details = match &usage.prompt_tokens_details {
        Some(details) => Some(
            serde_json::to_value(details)
                .and_then(serde_json::from_value::<PromptTokensDetails>)?,
        ),
        None => None,
    };
    Ok(EmbeddingResponse {
        object: LIST_OBJECT.to_owned(),
        data: records,
        model: model.unwrap_or_default(),
        usage: EmbeddingUsage {
            prompt_tokens: u32::try_from(usage.prompt_tokens)?,
            completion_tokens: u32::try_from(usage.completion_tokens)?,
            completion_tokens_details: None,
            prompt_tokens_details,
            total_tokens: u32::try_from(usage.total_tokens)?,
        },
    })
}
