use std::time::Duration;

use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::Headers;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::operation::OperationError;
use crate::prepared::body::{self, headers::supplied_error};
use crate::prepared::deployment::Deployment;

// The keywords main.py's custom_provider_map arms hand a handler that betterlite holds as data (L5016-L5033, L7284-L7295)
pub struct HandlerArguments {
    pub model: String,
    // the chat call's messages, or the embedding call's input
    pub content: JsonValue,
    pub optional_params: IndexMap<String, JsonValue>,
    // headers or litellm.headers or {}, which only the chat arm passes
    pub headers: Headers,
    // the deployment's own api_key and api_base; a value the OpenAI fallbacks filled stays None
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub timeout: Duration,
}

impl HandlerArguments {
    pub fn chat(request: &ChatRequest, deployment: &Deployment) -> Result<Self, OperationError> {
        let body::ChatRequestFields {
            messages,
            mut params,
        } = body::chat_request_fields(request)?;
        // completion() takes headers and metadata as its own kwargs, so neither reaches optional_params
        for owned in ["headers", "metadata"] {
            params.shift_remove(owned);
        }
        let supplied = request
            .supplied_headers()
            .map_err(supplied_error)?
            .unwrap_or_default();
        // an empty mapping is falsy, so the call's headers win only when they hold one
        let headers = match &deployment.legacy {
            Some(legacy) if supplied.is_empty() => legacy.settings.headers.clone(),
            Some(_) | None => supplied,
        };
        Ok(Self::configured(deployment, messages, params, headers))
    }

    pub fn embedding(
        request: &EmbeddingRequest,
        deployment: &Deployment,
    ) -> Result<Self, OperationError> {
        let mut params = body::request_fields(request, "embedding")?;
        let input = params.shift_remove("input").unwrap_or(JsonValue::Null);
        // embedding() reads model and metadata itself
        for owned in ["model", "metadata"] {
            params.shift_remove(owned);
        }
        Ok(Self::configured(deployment, input, params, Headers::new()))
    }

    fn configured(
        deployment: &Deployment,
        content: JsonValue,
        optional_params: IndexMap<String, JsonValue>,
        headers: Headers,
    ) -> Self {
        let legacy = deployment.legacy.as_ref();
        let key_configured = legacy.is_some_and(|inputs| inputs.key_configured);
        let base_configured = legacy.is_some_and(|inputs| inputs.base_configured);
        Self {
            model: deployment.model.clone(),
            content,
            optional_params,
            headers,
            api_key: deployment.api_key.clone().filter(|_key| key_configured),
            api_base: base_configured.then(|| deployment.api_base.clone()),
            timeout: deployment.timeout,
        }
    }
}

mod tests;
