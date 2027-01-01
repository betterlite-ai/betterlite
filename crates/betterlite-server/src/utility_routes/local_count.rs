use std::sync::Arc;

use betterlite_context::local_ttl_cache::CacheError;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{TextInput, TokenRequest};
use betterlite_tokenizer::count::runtime::runtime_counter;
use betterlite_tokenizer::engine::Engine;
use betterlite_tokenizer::media::error::MediaError;

use super::TokenCountRequest;
use super::UtilityRouteError;
use super::internal;
use super::local_content::{media_total, prepared_messages, used_tools};
use crate::state::ServerState;

const OPENAI_TOKENIZER: &str = "openai_tokenizer";
const HUGGINGFACE_TOKENIZER: &str = "huggingface_tokenizer";

pub(super) struct LocalCount {
    pub total_tokens: usize,
    pub tokenizer_type: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum LocalCountError {
    #[error(transparent)]
    Route(#[from] UtilityRouteError),
    #[error(transparent)]
    Count(#[from] CountError),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error("the image fetcher could not be built: {source}")]
    Fetch {
        #[source]
        source: CacheError,
    },
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("the token count does not fit in a machine word")]
    Overflow,
}

impl LocalCountError {
    fn into_route(self) -> UtilityRouteError {
        if let Self::Route(error) = self {
            return error;
        }
        internal(&self)
    }
}

// litellm.token_counter over B195's selection and B196's counter, because the proxy reports which tokenizer answered
pub(super) async fn count_local(
    state: &ServerState,
    model: &str,
    request: &TokenCountRequest,
) -> Result<LocalCount, UtilityRouteError> {
    count(state, model, request)
        .await
        .map_err(LocalCountError::into_route)
}

async fn count(
    state: &ServerState,
    model: &str,
    request: &TokenCountRequest,
) -> Result<LocalCount, LocalCountError> {
    let client = Arc::new(state.shared.client.clone());
    let counter = runtime_counter(&state.config, &client, &state.executor.model_cost)?;
    let (messages, media) = prepared_messages(request)?;
    let text = request
        .prompt
        .as_ref()
        .map(|prompt| TextInput::One(prompt.clone()));
    let tools = used_tools(request, messages.is_some());
    let token_request = TokenRequest {
        model,
        custom_tokenizer: None,
        text: text.as_ref(),
        messages: messages.as_deref(),
        count_response_tokens: Some(false),
        tools: tools.as_deref(),
        tool_choice: None,
    };
    let (total, selected) = counter.count_with_engine(&token_request).await?;
    let texter = counter.texter(&selected);
    let total_tokens = media_total(&texter, state, media, total).await?;
    let tokenizer_type = match selected.engine {
        Engine::Tiktoken(_) => OPENAI_TOKENIZER,
        Engine::HuggingFace(_) => HUGGINGFACE_TOKENIZER,
    };
    Ok(LocalCount {
        total_tokens,
        tokenizer_type,
    })
}
