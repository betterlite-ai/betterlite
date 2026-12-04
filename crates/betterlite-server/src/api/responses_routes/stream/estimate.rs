use async_trait::async_trait;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::response_synthetic_events::estimate::{
    EstimateRequest, TokenCountRequest, UsageTokenization,
};
use betterlite_core::api::responses_input_messages::error::InputMessagesError;
use betterlite_core::api::responses_input_messages::{InputRequest, input_messages};
use betterlite_core::shadow_requests::surfaces::environment::empty_cache;
use betterlite_models::decisions::Json;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message;

use crate::spend::estimates::counter::TokenizerCounter;

// LiteLLM's _estimate_usage_from_text over the router's tokenizer: the request input as messages, then the streamed text.
pub(super) struct StreamTokenization {
    counter: TokenizerCounter,
    cache: DualLocalCache,
}

impl StreamTokenization {
    pub(super) fn new(counter: TokenizerCounter) -> Option<Self> {
        let cache = empty_cache().ok()?;
        Some(Self { counter, cache })
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum EstimateError {
    #[error(transparent)]
    Messages(#[from] InputMessagesError),
    #[error(transparent)]
    Count(#[from] CountError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error("the estimated token count does not fit in an i64")]
    Overflow,
}

#[async_trait]
impl UsageTokenization for StreamTokenization {
    type Error = EstimateError;

    async fn messages(&self, request: &EstimateRequest<'_>) -> Result<Vec<Json>, Self::Error> {
        let input = match request.request_input {
            Json::Null => None,
            input => Some(input.clone()),
        };
        let instructions = match request.responses_api_request {
            Json::Object(fields) => match fields.get("instructions") {
                Some(Json::Text(text)) => Some(text.clone()),
                Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
                )
                | None => None,
            },
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        };
        let input_request = InputRequest {
            input,
            instructions,
        };
        let messages = input_messages(&input_request, false, ApiLimits::default(), &self.cache)?;
        messages
            .iter()
            .map(|message| transcode(message).map_err(EstimateError::from))
            .collect()
    }

    async fn count(&self, request: TokenCountRequest<'_>) -> Result<i64, Self::Error> {
        let messages = request
            .messages
            .map(|messages| {
                messages
                    .iter()
                    .map(|message| transcode(message))
                    .collect::<Result<Vec<Message>, _>>()
            })
            .transpose()?;
        let counted = self
            .counter
            .count_tokens(
                request.model,
                request.text,
                messages.as_deref(),
                request.count_response_tokens,
            )
            .await?;
        i64::try_from(counted).map_err(|_error| EstimateError::Overflow)
    }
}
