use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::text_completion::{
    ChatCallMode, TextCompletionCallInput, TextCompletionFailure,
};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::completion_chat_bridge::chat_request;
use betterlite_openai::completion_chat_bridge::openai as openai_text;
use betterlite_openai::completion_chat_bridge::reasoning::{Capabilities, Reasoning};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_openai::text_completion_request::{CompletionRequest, CompletionRequestError};
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_provider::operation::{ChatOperation, OperationError, OperationRequest};
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use std::sync::Arc;

use super::CompletionCalls;
use super::bridge::bridge_failure;
use crate::utility_routes::metadata::MetadataState;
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

pub(super) async fn openai_operation(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    mode: &ChatCallMode,
    mut chat: Box<ChatOperation>,
    paths: &[String],
) -> Result<OperationRequest, OperationError> {
    let request = &mut chat.request;
    // prepare rebuilds the request through serde, and the text headers never serialize
    let text = request.text_headers.take();
    let live = calls.execution.model_cost.load();
    let sets = calls.execution.catalog.get(&live, CompletionCatalog::grown);
    let flags = Capabilities::live(&live, &calls.catalog_keys);
    let config = Reasoning::for_model(&chat.model, flags, Some(&sets));
    let metadata = MetadataState::build(&calls.state.config, &live, None);
    let params = ChatParams {
        resolution: &metadata.resolution(),
        cost_map: &metadata.cost_map,
    };
    openai_text::prepare(request, &call.deployment, &config, paths, |hint| {
        params.supported_with_catalog(&chat.model, Some("openai"), hint, &config.catalog)
    })
    .await
    .map_err(|source| OperationError::Parameters { source })?;
    request.text_headers = text;
    if call.request.stream.is_none() {
        let marker = TEXT_COMPLETION_STREAM_ABSENT.to_owned();
        request.passthrough.insert(marker, JsonValue::Bool(true));
    }
    Ok(match mode {
        ChatCallMode::Buffered => OperationRequest::Chat(chat),
        ChatCallMode::Streamed => OperationRequest::Stream(chat),
    })
}
