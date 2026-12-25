use std::sync::{Arc, Mutex};

use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::MessagesCallError;
use super::outcome::{MessagesDispatch, MessagesOutcome};
use super::stream_cache::{replayed, written};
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

// litellm.anthropic_messages under the client decorator: a stored message or stream answers without the provider, and a miss is stored as it returns or as its stream ends
pub(super) async fn cached_dispatch(
    cache: Option<&MessagesCache>,
    dispatch: &dyn MessagesDispatch,
    data: JsonMap,
    deployment: &ChatDeployment,
    logging: Option<Arc<Mutex<LoggingState>>>,
) -> Result<MessagesOutcome, MessagesCallError> {
    let Some(mut attempt) = begin(cache, &data, deployment).await else {
        return dispatch.dispatch(data, logging).await;
    };
    if let Found::Hit { answer, cache_key } = attempt.found().await {
        match hit_outcome(answer, cache_key) {
            Ok(Some(outcome)) => return Ok(outcome),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "the cached message could not be read"),
        }
    }
    // the post-call hook and the usage strip run on the route afterwards, so the provider's own message is stored
    match dispatch.dispatch(data, logging).await? {
        MessagesOutcome::Message { body, hidden } => {
            match transcode::<_, Json>(&body) {
                Ok(stored) => attempt.store(&CacheableResult::Other(stored)),
                Err(error) => {
                    tracing::warn!(%error, "the answer was not stored in the response cache");
                }
            }
            Ok(MessagesOutcome::Message { body, hidden })
        }
        MessagesOutcome::Stream { source, hidden } => Ok(MessagesOutcome::Stream {
            source: written(attempt, source),
            hidden,
        }),
    }
}

// the Messages route logs no success yet (B10347, B10348), so a hit is recorded on no logging state; docs/deviations/B125.yaml
async fn begin(
    cache: Option<&MessagesCache>,
    data: &JsonMap,
    deployment: &ChatDeployment,
) -> Option<Box<CacheAttempt>> {
    let held = cache?;
    let step = cache_step(&held.slot, &held.server).await?;
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::AnthropicMessages,
        deployment,
        data,
        logging: None,
    })
}

// a stored dict goes out as it was sent: it has no _hidden_params, so LiteLLM stamps no key on it; a replayed stream carries the key in its own
fn hit_outcome(
    answer: CachedAnswer,
    cache_key: Option<String>,
) -> Result<Option<MessagesOutcome>, ResponseRewriteError> {
    let CachedAnswer { shape, hidden } = answer;
    let mut stamped: JsonMap = transcode(&hidden)?;
    match shape {
        AnswerShape::Body(body) => Ok(Some(MessagesOutcome::Message {
            body: transcode(&body)?,
            hidden: stamped,
        })),
        AnswerShape::Events(events) => {
            if let Some(key) = cache_key {
                stamped.insert("cache_key".to_owned(), JsonValue::String(key));
            }
            Ok(Some(MessagesOutcome::Stream {
                source: replayed(events),
                hidden: stamped,
            }))
        }
        // chat chunks never come back for a Messages call, so the call goes upstream
        AnswerShape::Chunks(_) => Ok(None),
    }
}
