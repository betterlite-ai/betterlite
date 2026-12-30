use std::sync::{Arc, Mutex};

use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;

use super::MessagesCallError;
use super::outcome::{MessagesDispatch, MessagesOutcome};
use super::stream_cache::{replayed, written};
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{CacheStepSlot, Found, cache_step};
use crate::state::ServerState;

pub(crate) mod routed;

// the route's cache step and the server state it is built from on the first call
pub struct MessagesCache {
    pub(crate) slot: CacheStepSlot,
    pub(crate) server: Arc<ServerState>,
}

// what a Messages call answers with, whichever caller holds it: a stored answer turns into it, and a fresh one is stored on its way out
trait CachedOutcome: Sized {
    // a stored dict goes out as it was sent: it has no _hidden_params, so LiteLLM stamps no key on it
    fn message(body: JsonObject, hidden: JsonObject) -> Result<Self, ResponseRewriteError>;

    // B980's cached iterator over the stored events, whose hidden params carry the key
    fn replay(events: Vec<String>, hidden: JsonObject) -> Result<Self, ResponseRewriteError>;

    // the post-call hook and the usage strip run on the route afterwards, so the provider's own answer is stored
    fn stored(self, attempt: Box<CacheAttempt>) -> Self;
}

// litellm.anthropic_messages under the client decorator: a stored message or stream answers without the provider, and a miss is stored as it returns or as its stream ends
pub(super) async fn cached_dispatch(
    cache: Option<&MessagesCache>,
    dispatch: &dyn MessagesDispatch,
    data: JsonMap,
    deployment: &ChatDeployment,
    logging: Option<Arc<Mutex<LoggingState>>>,
) -> Result<MessagesOutcome, MessagesCallError> {
    let step = match cache {
        Some(held) => cache_step(&held.slot, &held.server).await,
        None => None,
    };
    // the Messages route logs no success yet (B10347, B10348), so a hit is recorded on no logging state; docs/deviations/B125.yaml
    let attempt = step.and_then(|opened| {
        opened.begin(AttemptInput {
            call_type: CachingSupportedCallType::AnthropicMessages,
            target: CallTarget::Routed(deployment),
            data: &data,
            logging: None,
        })
    });
    answered(attempt, dispatch.dispatch(data, logging)).await
}

// wrapper_async around one call: the lookup first, then the call only on a miss
fn answered<'call, O, E, F>(
    lookup: Option<Box<CacheAttempt>>,
    call: F,
) -> BoxFuture<'call, Result<O, E>>
where
    O: CachedOutcome + Send,
    E: Send,
    F: Future<Output = Result<O, E>> + Send + 'call,
{
    Box::pin(async move {
        let Some(mut attempt) = lookup else {
            return call.await;
        };
        if let Found::Hit { answer, cache_key } = attempt.found().await {
            match hit_outcome(answer, cache_key) {
                Ok(Some(outcome)) => return Ok(outcome),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "the cached message could not be read"),
            }
        }
        Ok(call.await?.stored(attempt))
    })
}

// a replayed stream carries the key in its own hidden params
fn hit_outcome<O>(
    answer: CachedAnswer,
    cache_key: Option<String>,
) -> Result<Option<O>, ResponseRewriteError>
where
    O: CachedOutcome,
{
    let CachedAnswer { shape, mut hidden } = answer;
    match shape {
        AnswerShape::Body(body) => O::message(body, hidden).map(Some),
        AnswerShape::Events(events) => {
            if let Some(key) = cache_key {
                hidden.insert("cache_key".to_owned(), Json::Text(key));
            }
            O::replay(events, hidden).map(Some)
        }
        // chat chunks never come back for a Messages call, so the call goes upstream
        AnswerShape::Chunks(_) => Ok(None),
    }
}

impl CachedOutcome for MessagesOutcome {
    fn message(body: JsonObject, hidden: JsonObject) -> Result<Self, ResponseRewriteError> {
        Ok(Self::Message {
            body: transcode(&body)?,
            hidden: transcode(&hidden)?,
        })
    }

    fn replay(events: Vec<String>, hidden: JsonObject) -> Result<Self, ResponseRewriteError> {
        Ok(Self::Stream {
            source: replayed(events),
            hidden: transcode(&hidden)?,
        })
    }

    fn stored(self, attempt: Box<CacheAttempt>) -> Self {
        match self {
            Self::Message { body, hidden } => {
                match transcode::<_, Json>(&body) {
                    Ok(stored) => attempt.store(&CacheableResult::Other(stored)),
                    Err(error) => {
                        tracing::warn!(%error, "the answer was not stored in the response cache");
                    }
                }
                Self::Message { body, hidden }
            }
            Self::Stream { source, hidden } => Self::Stream {
                source: written(attempt, source),
                hidden,
            },
        }
    }
}
