mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_error::error::class_message;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::arguments::json::Json;

use super::google_sdk_call::{GoogleSdkCall, converted};
use crate::api::genai_routes::ports::{
    TokenCountOriginal, TokenCountRequest, TokenCountResponse, TokenCounter, TranslateContents,
};
use crate::state::ServerState;
use crate::utility_routes::{
    TokenCountRequest as UtilityRequest, UtilityRouteError, error_response, token_counter,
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
    fn messages(
        &self,
        model: &str,
        contents: &Json,
    ) -> Result<Vec<ChatMessage>, Box<ProxyException>> {
        self.google_sdk_call
            .session
            .translate_contents(model, contents)
            .map_err(|error| exception(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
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
    ) -> Result<Option<TokenCountResponse>, Box<ProxyException>> {
        let conversion_error =
            |error| exception(StatusCode::INTERNAL_SERVER_ERROR, class_message(&error));
        let input = UtilityRequest {
            model: request.model.clone(),
            contents: Some(converted(&request.contents).map_err(conversion_error)?),
            messages: Some(converted(&request.messages).map_err(conversion_error)?),
            prompt: None,
            tools: None,
            system: None,
        };
        let response = token_counter(&self.state, &input, call_endpoint)
            .await
            .map_err(counter_exception)?;
        let original_response = response
            .original_response
            .map(converted::<_, TokenCountOriginal>)
            .transpose()
            .map_err(conversion_error)?;
        Ok(Some(TokenCountResponse {
            total_tokens: response.total_tokens,
            original_response,
        }))
    }
}

fn counter_exception(error: UtilityRouteError) -> Box<ProxyException> {
    if let UtilityRouteError::Proxy(raised) = error {
        return raised;
    }
    // The utility route hides the upstream error body on an uncaught provider failure.
    let status = error_response(error).status();
    exception(status, status.to_string())
}

fn exception(status: StatusCode, message: String) -> Box<ProxyException> {
    Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: openai_error_type_for(status.as_u16()).to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status.as_u16())),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}
