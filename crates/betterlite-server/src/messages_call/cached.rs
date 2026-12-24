use std::sync::Arc;

use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::MessagesCallError;
use super::outcome::{MessagesDispatch, MessagesOutcome};
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::AttemptInput;
use crate::app::inference::response_cache::{CacheStepSlot, Found, cache_step};
use crate::state::ServerState;

// the route's cache step and the server state it is built from on the first call
pub(crate) struct MessagesCache {
    pub(crate) slot: CacheStepSlot,
    pub(crate) server: Arc<ServerState>,
}

// litellm.anthropic_messages under the client decorator: a stored message answers without the provider, and a miss is stored as the call returns
pub(super) async fn cached_dispatch(
    cache: Option<&MessagesCache>,
    dispatch: &dyn MessagesDispatch,
    data: JsonMap,
    deployment: &ChatDeployment,
) -> Result<MessagesOutcome, MessagesCallError> {
    let Some(mut attempt) = begin(cache, &data, deployment).await else {
        return dispatch.dispatch(data).await;
    };
    if let Found::Hit {
        answer:
            CachedAnswer {
                shape: AnswerShape::Body(body),
                hidden,
            },
        ..
    } = attempt.found().await
    {
        match hit_outcome(&body, &hidden) {
            Ok(outcome) => return Ok(outcome),
            Err(error) => tracing::warn!(%error, "the cached message could not be read"),
        }
    }
    let outcome = dispatch.dispatch(data).await?;
    // the post-call hook and the usage strip run on the route afterwards, so the provider's own message is stored
    if let MessagesOutcome::Message { body, .. } = &outcome {
        match transcode::<_, Json>(body) {
            Ok(stored) => attempt.store(&CacheableResult::Other(stored)),
            Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
        }
    }
    Ok(outcome)
}

// the route keeps no logging state at this step, so a hit is not recorded on one
async fn begin(
    cache: Option<&MessagesCache>,
    data: &JsonMap,
    deployment: &ChatDeployment,
) -> Option<Box<CacheAttempt>> {
    let held = cache?;
    // the Messages stream writer and the cached stream replay are not wired yet, so a stream goes upstream uncached
    if data.get("stream").and_then(JsonValue::as_bool) == Some(true) {
        return None;
    }
    let step = cache_step(&held.slot, &held.server).await?;
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::AanthropicMessages,
        deployment,
        data,
        logging: None,
    })
}

// the stored dict as it was sent; it has no _hidden_params, so LiteLLM stamps no cache key on it and the route sends no x-litellm-cache-key
fn hit_outcome(
    body: &JsonObject,
    hidden: &JsonObject,
) -> Result<MessagesOutcome, ResponseRewriteError> {
    Ok(MessagesOutcome::Message {
        body: transcode(body)?,
        hidden: transcode(hidden)?,
    })
}
