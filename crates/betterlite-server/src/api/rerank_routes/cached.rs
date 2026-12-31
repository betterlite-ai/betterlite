use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{Found, cache_step};

use super::{RerankCache, RerankRouteState};

// litellm.arerank(**data) under the client decorator: a hit answers without the provider, a miss stores its answer
pub(super) async fn direct_rerank(
    state: &RerankRouteState,
    args: AsyncRerankArgs,
    hooked: &RequestData,
) -> Result<RerankResponse, RerankException> {
    let mut attempt = rerank_attempt(state.cache.as_ref(), hooked, &args.model).await;
    if let Some(cache) = attempt.as_mut()
        && let Found::Hit { answer, cache_key } = cache.found().await
        && let Some(response) = hit_response(answer, cache_key)
    {
        return Ok(response);
    }
    let response = state.sdk.arerank(args).await?;
    store_rerank(attempt.as_deref(), &response);
    Ok(response)
}

// without a router the kwargs are the request alone, so the lookup runs whenever a cache exists
async fn rerank_attempt(
    cache: Option<&RerankCache>,
    hooked: &RequestData,
    model: &str,
) -> Option<Box<CacheAttempt>> {
    let route = cache?;
    let step = cache_step(&route.slot, &route.server).await?;
    let JsonValue::Object(data) = serde_json::to_value(hooked).ok()? else {
        return None;
    };
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::Arerank,
        target: CallTarget::Direct { model },
        data: &data,
        logging: None,
    })
}

// B4302's RerankResponse, with the key the handler stamped on its hidden params for the cache key header
pub(crate) fn hit_response(
    answer: CachedAnswer,
    cache_key: Option<String>,
) -> Option<RerankResponse> {
    let AnswerShape::Body(body) = answer.shape else {
        return None;
    };
    let decoded =
        serde_json::to_value(Json::Object(body)).and_then(serde_json::from_value::<RerankResponse>);
    let mut response = match decoded {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, "the cached rerank answer could not be read");
            return None;
        }
    };
    response.hidden_params.extend(answer.hidden);
    if let Some(key) = cache_key {
        response
            .hidden_params
            .insert("cache_key".to_owned(), Json::Text(key));
    }
    Some(response)
}

// wrapper_async stores the provider's answer after the call
pub(crate) fn store_rerank(attempt: Option<&CacheAttempt>, response: &RerankResponse) {
    let Some(cache) = attempt else {
        return;
    };
    match serde_json::to_value(response).and_then(serde_json::from_value::<Json>) {
        Ok(body) => cache.store(&CacheableResult::Rerank(body)),
        Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
    }
}
