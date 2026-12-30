mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::genai_chat_input::GenAiInputError;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::arguments::json::Json;

use super::google_sdk_call::{GoogleSdkCall, converted};
use crate::api::genai_routes::ports::{
    TokenCountOriginal, TokenCountRequest, TokenCountResponse, TokenCounter, TranslateContents,
};
use crate::state::ServerState;
use crate::utility_routes::{
    TokenCountRequest as UtilityRequest, UtilityRouteError, token_counter,
};

pub struct ContentTranslator {
    google_sdk_call: Arc<GoogleSdkCall>,
}

impl ContentTranslator {
    #[must_use]
    pub fn new(call: Arc<GoogleSdkCall>) -> Arc<Self> {
        Arc::new(Self {
            google_sdk_call: call,
        })
    }
}

impl TranslateContents for ContentTranslator {
    fn messages(&self, model: &str, contents: &Json) -> Result<Vec<ChatMessage>, GenAiInputError> {
        self.google_sdk_call
            .session
            .translate_contents(model, contents)
    }
}

pub struct ProxyTokenCounter {
    state: Arc<ServerState>,
}

impl ProxyTokenCounter {
    #[must_use]
    pub fn new(state: &Arc<ServerState>) -> Arc<Self> {
        Arc::new(Self {
            state: Arc::clone(state),
        })
    }
}

#[async_trait]
impl TokenCounter for ProxyTokenCounter {
    async fn count_tokens(
        &self,
        request: &TokenCountRequest,
        call_endpoint: bool,
    ) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
        // a value that does not convert raises out of LiteLLM's route uncaught, and Starlette answers it with its generic 500
        let uncaught = |error: ErrorClass| {
            let message = class_message(&error);
            tracing::error!(%message, "the countTokens data does not convert");
            UtilityRouteError::Internal { message }
        };
        let input = UtilityRequest {
            model: request.model.clone(),
            contents: Some(converted(&request.contents).map_err(uncaught)?),
            messages: Some(converted(&request.messages).map_err(uncaught)?),
            prompt: None,
            tools: None,
            system: None,
        };
        let response = token_counter(&self.state, &input, call_endpoint).await?;
        let original_response = response
            .original_response
            .map(converted::<_, TokenCountOriginal>)
            .transpose()
            .map_err(uncaught)?;
        Ok(Some(TokenCountResponse {
            total_tokens: response.total_tokens,
            original_response,
        }))
    }
}
