use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::text_completion::{ChatCallMode, TextCompletionCallInput};
use betterlite_openai::completion_chat_bridge::openai as openai_text;
use betterlite_openai::completion_chat_bridge::reasoning::{Capabilities, Reasoning};
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_provider::operation::{ChatOperation, OperationError, OperationRequest};
use betterlite_provider::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;

use crate::routes::completions::CompletionCalls;
use crate::utility_routes::metadata::MetadataState;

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
