use betterlite_core::operation::text_completion::{TextCompletionCallInput, TextCompletionFailure};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::completion_chat_bridge::chat_request;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_openai::text_completion_request::{CompletionRequest, CompletionRequestError};
use betterlite_provider::provider::Provider;
use std::sync::Arc;

use super::CompletionCalls;
use super::bridge::bridge_failure;
use betterlite_context::non_default_params::Params;

// With drop_params the text transport's optional_params selects supported fields after typed decoding.
pub(super) fn parse_input(
    encoded: &[u8],
    drop_params: bool,
) -> Result<CompletionRequest, CompletionRequestError> {
    if drop_params {
        serde_json::from_slice(encoded).map_err(|source| CompletionRequestError::Body { source })
    } else {
        CompletionRequest::parse(encoded)
    }
}

// The Azure globals' headers are the configured fallback for the selected provider's text headers.
pub(super) fn call_input(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
) -> Result<ChatRequest, TextCompletionFailure> {
    let globals = &calls.state.config.sections.azure_provider_globals.globals;
    chat_input(
        call.request,
        Provider::slug(&call.deployment),
        globals.headers.as_ref(),
    )
}

// chat_request converts text parameters. The selected provider's headers ride beside the chat JSON.
pub(super) fn chat_input(
    request: &CompletionRequest,
    provider: &str,
    defaults: Option<&Headers>,
) -> Result<ChatRequest, TextCompletionFailure> {
    const AFFINITY_FIELDS: &str =
        "session_id litellm_session_id provider_affinity_header metadata litellm_metadata";
    let mut chat = chat_request(request).map_err(bridge_failure)?;
    for key in ["api_version", "ttl", "drop_params"] {
        if let Some(value) = request.passthrough.get(key) {
            chat.passthrough.insert(key.to_owned(), value.clone());
        }
    }
    let mut params = Params::new();
    for key in AFFINITY_FIELDS.split_whitespace() {
        if let Some(value) = request.passthrough.get(key) {
            let item = serde_json::from_value(value.clone())
                .map_err(|error| TextCompletionFailure::new(400, None, error.to_string()))?;
            params.insert(key.to_owned(), item);
        }
    }
    let headers = TextHeaders::prepare(request, &params, provider, defaults);
    chat.text_headers = Some(Arc::new(headers.map_err(bridge_failure)?));
    Ok(chat)
}
