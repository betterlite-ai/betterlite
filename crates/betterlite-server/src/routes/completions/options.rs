use betterlite_core::operation::text_completion::TextCompletionFailure;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::completion_chat_bridge::chat_request;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::text_completion_request::{CompletionRequest, CompletionRequestError};

use super::bridge::bridge_failure;
use betterlite_context::non_default_params::Params;
use betterlite_provider::prepared::TextHeaders;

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

// chat_request converts text parameters. Provider options travel separately on the chat call.
pub(super) fn chat_input(
    request: &CompletionRequest,
) -> Result<ChatRequest, TextCompletionFailure> {
    let mut chat = chat_request(request).map_err(bridge_failure)?;
    for key in ["api_version", "ttl", "drop_params"] {
        if let Some(value) = request.passthrough.get(key) {
            chat.passthrough.insert(key.to_owned(), value.clone());
        }
    }
    Ok(chat)
}

pub(super) fn text_headers(
    request: &CompletionRequest,
    provider: &str,
    defaults: Option<&Headers>,
) -> Result<TextHeaders, TextCompletionFailure> {
    const AFFINITY_FIELDS: &str =
        "session_id litellm_session_id provider_affinity_header metadata litellm_metadata";
    let mut params = Params::new();
    for key in AFFINITY_FIELDS.split_whitespace() {
        if let Some(value) = request.passthrough.get(key) {
            let item = serde_json::from_value(value.clone())
                .map_err(|error| TextCompletionFailure::new(400, None, error.to_string()))?;
            params.insert(key.to_owned(), item);
        }
    }
    TextHeaders::prepare(request, &params, provider, defaults).map_err(bridge_failure)
}
