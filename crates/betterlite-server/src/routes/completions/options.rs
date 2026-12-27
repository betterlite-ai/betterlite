use betterlite_core::operation::text_completion::TextCompletionFailure;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::completion_chat_bridge::chat_request;
use betterlite_openai::text_completion_request::{CompletionRequest, CompletionRequestError};

use super::bridge::bridge_failure;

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
    if let Some(headers) = &request.extra_headers {
        let value = serde_json::to_value(headers)
            .map_err(|error| TextCompletionFailure::internal(&error.to_string()))?;
        chat.passthrough
            .insert(String::from("extra_headers"), value);
    }
    Ok(chat)
}
