use std::mem;
use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_cache::embedding_merge::response::CachedEmbeddingResponse;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_config::sections::deployment_request_params::EmbeddingDefaults;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::embedding::{EmbeddingResult, WireResponse};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::{EmbeddingRequest, EmbeddingResponse};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::provider::Provider;
use chrono::{DateTime, FixedOffset, Utc};

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::embedding::{
    client_answer, merged_answer, stored_embeddings,
};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{Found, cache_step};
use crate::app::inference::success_logging::FullReply;
use crate::state::ServerState;

use super::EmbeddingState;
use super::read_through::SelectedRoute;

// a complete hit answers without the provider; anything else calls it and keeps what the store and the merge need
pub(super) enum Lookup {
    Answered(EmbeddingResult),
    Call(Option<Pending>),
}

// the answer the client and the post-call hook get, and what the route's success log reads
pub(super) struct Served {
    pub(super) answer: EmbeddingResult,
    pub(super) logged: Logged,
}

pub(super) enum Logged {
    // wrapper_async logs the result it returns
    Answer,
    // a partial hit logs the provider's own result, since _combine_cached_embedding_response_with_api_result builds the answer after the log
    Provider(EmbeddingResponse),
    // _async_log_cache_hit_on_callbacks logs a complete hit with cache_hit=True as it is served
    CacheHit,
}

impl Logged {
    // the result the success exit logs, read from the served body before the post-call hook rewrites it
    pub(super) fn reply(
        self,
        served: &JsonValue,
        answered_at: DateTime<FixedOffset>,
    ) -> Result<FullReply, serde_json::Error> {
        let (logged, answered) = match self {
            Self::Answer => (serde_json::from_value::<Json>(served.clone())?, answered_at),
            Self::Provider(own) => {
                let provider = serde_json::to_value(WireResponse::from(&own))
                    .and_then(serde_json::from_value::<Json>)?;
                (provider, answered_at)
            }
            Self::CacheHit => {
                let mut hit = serde_json::from_value::<Json>(served.clone())?;
                // the success exit reads the verdict off the hidden params, and a hit costs nothing
                if let Json::Object(fields) = &mut hit {
                    let hidden = JsonObject::from([("cache_hit".to_owned(), Json::Bool(true))]);
                    fields.insert("_hidden_params".to_owned(), Json::Object(hidden));
                }
                (hit, Utc::now().fixed_offset())
            }
        };
        Ok(FullReply {
            result: SuccessResult::Embeddings(logged),
            answered_at: answered,
        })
    }
}

pub(super) struct Pending {
    attempt: Box<CacheAttempt>,
    cached: Option<CachedEmbeddingResponse>,
}

#[derive(serde::Deserialize)]
struct HubDefaults {
    input_type: Option<String>,
}

pub(super) fn selected_input_type(
    deployment: &ChatDeployment,
    defaults: &EmbeddingDefaults,
) -> Option<String> {
    if Provider::slug(deployment) != "huggingface" {
        return None;
    }
    match serde_json::to_value(defaults).and_then(serde_json::from_value::<HubDefaults>) {
        Ok(fields) => fields.input_type,
        Err(error) => {
            tracing::warn!(%error, "could not read the selected Hugging Face task");
            None
        }
    }
}

// the client decorator over aembedding, built from the request data the hooks left
pub(super) async fn embedding_attempt(
    state: &EmbeddingState,
    server: &ServerState,
    (deployment, input_type): &SelectedRoute,
    data: &JsonMap,
) -> Option<Box<CacheAttempt>> {
    // A Hub task can be selected at dispatch, after a per-input hit would have removed the source or a comparison.
    if Provider::slug(deployment) == "huggingface" {
        let task = match data.get("input_type") {
            None | Some(JsonValue::Null) => input_type.as_deref(),
            Some(value) => value.as_str(),
        };
        if deployment.litellm_model.contains("sentence-transformers")
            || !matches!(task, Some("embed" | "feature-extraction"))
        {
            return None;
        }
    }
    let step = cache_step(&state.cache, server).await?;
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::Aembedding,
        target: CallTarget::Routed(deployment),
        data,
        // an embedding lookup records no hit context on the logging object; the route logs the served answer itself
        logging: None,
    })
}

// one read per input; a partial hit sends only the inputs the cache did not hold
pub(super) async fn looked_up(
    attempt: Option<Box<CacheAttempt>>,
    request: &mut EmbeddingRequest,
) -> Lookup {
    let Some(mut started) = attempt else {
        return Lookup::Call(None);
    };
    match started.found().await {
        Found::Embeddings {
            cached: Some(cached),
            complete: true,
            ..
        } => match client_answer(
            cached.model,
            cached.data.into_iter().flatten().collect(),
            &cached.usage.unwrap_or_default(),
        ) {
            Ok(response) => Lookup::Answered(EmbeddingResult {
                response,
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            }),
            Err(error) => {
                tracing::warn!(%error, "the cached embeddings could not answer the call");
                Lookup::Call(None)
            }
        },
        Found::Embeddings {
            cached, uncached, ..
        } => {
            request.input = uncached;
            Lookup::Call(Some(Pending {
                attempt: started,
                cached,
            }))
        }
        Found::Skipped | Found::Miss | Found::Hit { .. } => Lookup::Call(Some(Pending {
            attempt: started,
            cached: None,
        })),
    }
}

// wrapper_async: the provider's answer is stored and logged first, then merged with the cached entries in input order
pub(super) fn finished(pending: Option<Pending>, result: EmbeddingResult) -> Served {
    let mut served = Served {
        answer: result,
        logged: Logged::Answer,
    };
    let Some(call) = pending else {
        return served;
    };
    match stored_embeddings(&served.answer.response) {
        Ok(stored) => call.attempt.store(&stored),
        Err(error) => {
            tracing::warn!(%error, "the embeddings were not stored in the response cache");
        }
    }
    let Some(cached) = call.cached else {
        return served;
    };
    match merged_answer(cached, &served.answer.response, call.attempt.started) {
        Ok(merged) => {
            let own = mem::replace(&mut served.answer.response, merged);
            served.logged = Logged::Provider(own);
        }
        Err(error) => tracing::warn!(%error, "the cached embeddings could not be merged"),
    }
    served
}
