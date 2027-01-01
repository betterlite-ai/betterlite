use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_router_ports::completion_ports::api_base::RuntimeApiBase;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::ApiBaseLookup as _;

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
    if let Some(route) = state.cache.as_ref()
        && let Some(cache) = attempt.as_mut()
        && let Found::Hit { answer, cache_key } = cache.found().await
        && let Some(mut response) = hit_response(answer, cache_key)
    {
        let hit = route
            .direct
            .served_hit(&args.model, hooked, &mut response, None);
        hit.await?;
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

// set_hidden_params on a routed hit: get_llm_provider strips the provider first, so get_api_base reads the bare model
pub(crate) fn stamp_routed_hit(
    response: &mut RerankResponse,
    lookup: &RuntimeApiBase,
    model: &str,
    request: &RequestMap,
) {
    let hidden = &mut response.hidden_params;
    // the replay's read time is no provider call, so the timing takes the cache read instead
    hidden.remove("_response_ms");
    let provider = ResolutionRequest {
        model,
        custom_llm_provider: request.get("custom_llm_provider").and_then(as_text),
        api_base: request.get("api_base").and_then(as_text),
        api_key: None,
    };
    let snapshot = lookup.tables.model_cost.load();
    let bare = resolve(&provider, &lookup.tables.context(&snapshot));
    if let Some(api_base) = bare
        .ok()
        .and_then(|found| lookup.api_base(&found.model, request))
    {
        hidden.insert("api_base".to_owned(), Json::Text(api_base));
    }
    if let Some(Json::Object(info)) = request.get("model_info")
        && let Some(Json::Text(id)) = info.get("id")
    {
        hidden.insert("model_id".to_owned(), Json::Text(id.clone()));
    }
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
