use std::sync::PoisonError;

use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::image_generation_call::operations::{BranchAnswer, OpenAiRequest};
use betterlite_core::operation::image_generation::ImageGenerationResult;
use betterlite_error::dispatch::RawException;
use betterlite_openai::api::image_contracts::records::ImageResponse;
use betterlite_openai::image_generation::call::{
    ImageGenerationCall as SdkImageGenerationCall, prepare_image_call,
};
use betterlite_openai::image_generation::error::ImageGenerationSource;
use betterlite_openai::image_generation::request::send_image_generation;

use super::seam::RouteImageOperations;

// openai_chat_completions.image_generation: the OpenAI SDK request that ModelScope and the OpenAI-compatible hosts share
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &OpenAiRequest<'_>,
) -> Result<BranchAnswer, Box<RawException>> {
    let model = request.model.unwrap_or_default();
    let mut optional_params = request.optional_params.clone();
    // a null or non-text prompt overrides the SDK's own field through its params, as the route sent it before
    if let Some(prompt) = &operations.prompt_override {
        optional_params.insert(String::from("prompt"), prompt.clone());
    }
    let call = SdkImageGenerationCall {
        model: model.to_owned(),
        prompt: request.prompt.to_owned(),
        optional_params,
        api_key: request.api_key.cloned(),
        api_base: request.api_base.map(str::to_owned),
        organization: request.organization.map(str::to_owned),
        headers: (!request.headers.is_empty()).then(|| request.headers.clone()),
        timeout: request.timeout,
        delegate_async: false,
        now_seconds: request.now_seconds,
    };
    let prepared = prepare_image_call(call).map_err(|failure| raised(&failure.source, model))?;
    let client = &operations.calls.executor.client;
    let outcome = send_image_generation(&prepared, client)
        .await
        .map_err(|source| raised(&source, model))?;
    let kept = ImageGenerationResult {
        reply: outcome.reply,
        body: outcome.original_response,
    };
    *operations
        .kept
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(kept);
    Ok(BranchAnswer {
        response: ImageResponse::default(),
        hidden_model: None,
    })
}

// the SDK's status reaches exception_type, which maps an OpenAI failure by its code; no code is a connection error
fn raised(source: &ImageGenerationSource, model: &str) -> Box<RawException> {
    let message = source.to_string();
    let mut failure = provider_failure(500, &message, model, "openai", "APIError");
    failure.status_code = source.status().code();
    if failure.status_code.is_none() {
        failure.exception_type = String::from("APIConnectionError");
    }
    Box::new(failure)
}
