use std::sync::Arc;

use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use tokio::sync::OnceCell;

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget, FormedCall};
use crate::app::inference::response_cache::{Found, cache_step};
use crate::state::ServerState;

use super::{RerankCache, RerankRouter};

impl RerankCache {
    // one step slot per route set or router attempt executor, built on its first call over the server's response cache
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        Self {
            slot: Arc::new(OnceCell::new()),
            server: Arc::clone(server),
        }
    }

    // litellm.arerank(**data) without a router: the request data alone keys the call, so the lookup runs whenever a cache exists
    pub(crate) async fn direct(&self, data: &JsonMap, model: &str) -> Option<Box<CacheAttempt>> {
        let step = cache_step(&self.slot, &self.server).await?;
        step.begin(AttemptInput {
            call_type: CachingSupportedCallType::Arerank,
            target: CallTarget::Direct { model },
            data,
            logging: None,
        })
    }

    // the router's attempt formed {**deployment params, "caching", "client", **kwargs}, which key the call in their order
    pub(crate) async fn formed(&self, args: &RequestMap) -> Option<Box<CacheAttempt>> {
        let step = cache_step(&self.slot, &self.server).await?;
        step.begin_formed(FormedCall {
            call_type: CachingSupportedCallType::Arerank,
            args,
            logging: None,
        })
    }
}

// the route's own no-router branch, keyed on the data the hooks left
pub(super) async fn hooked_attempt(
    cache: Option<&RerankCache>,
    hooked: &RequestData,
    model: &str,
) -> Option<Box<CacheAttempt>> {
    let route = cache?;
    let JsonValue::Object(data) = serde_json::to_value(hooked).ok()? else {
        return None;
    };
    route.direct(&data, model).await
}

// litellm.arerank under the client decorator: a hit answers without the provider, a miss stores its answer
pub(crate) async fn cached_rerank(
    mut attempt: Option<Box<CacheAttempt>>,
    sdk: &dyn RerankRouter,
    args: AsyncRerankArgs,
) -> Result<RerankResponse, RerankException> {
    if let Some(response) = rerank_hit(attempt.as_deref_mut()).await {
        return Ok(response);
    }
    let response = sdk.arerank(args).await?;
    if let Some(cache) = attempt.as_deref() {
        store_rerank(cache, &response);
    }
    Ok(response)
}

// _async_get_cache's full hit, which returns before the call and its metadata step
pub(crate) async fn rerank_hit(attempt: Option<&mut CacheAttempt>) -> Option<RerankResponse> {
    let Found::Hit { answer, cache_key } = attempt?.found().await else {
        return None;
    };
    hit_response(answer, cache_key)
}

// B4302's RerankResponse, with the key the handler stamped on its hidden params for the cache key header
fn hit_response(answer: CachedAnswer, cache_key: Option<String>) -> Option<RerankResponse> {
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

// model_dump_json leaves the private hidden params out of what the cache stores
pub(crate) fn store_rerank(cache: &CacheAttempt, response: &RerankResponse) {
    match serde_json::to_value(response).and_then(serde_json::from_value::<Json>) {
        Ok(body) => cache.store(&CacheableResult::Rerank(body)),
        Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
    }
}
