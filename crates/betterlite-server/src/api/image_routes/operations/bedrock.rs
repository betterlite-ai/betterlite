use std::time::SystemTime;

use betterlite_bedrock::image_call::error::ImageCallError;
use betterlite_bedrock::image_call::plan::ImageEnvironment;
use betterlite_bedrock::image_models::params::Params as BedrockParams;
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::image_generation_call::operations::{BedrockRequest, BranchAnswer};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::image_contracts::records::{ImageData, ImageResponse};
use betterlite_provider::bedrock_image_dispatch::call::{
    BedrockImageOperation, GenerateOperation, Transport,
};
use betterlite_provider::bedrock_image_dispatch::error::BedrockImageError;
use betterlite_provider::bedrock_image_dispatch::execute::dispatch;
use betterlite_provider::bedrock_image_dispatch::{BedrockImageRequest, BedrockImageResult};
use betterlite_provider::operation::{OperationRequest, OperationResult};

use super::super::success::now_seconds;
use super::seam::{RouteImageOperations, looked_up};
use crate::api::responses_read_routes::processor::ServerProcessor;

const BEARER_TOKEN_NAME: &str = "AWS_BEARER_TOKEN_BEDROCK";

// bedrock_image_generation.image_generation: B634's generation leaf, signed with the process's AWS credential chain
pub(super) async fn send(
    operations: &RouteImageOperations<'_>,
    request: &BedrockRequest<'_>,
    logging: &mut LoggingState,
) -> Result<BranchAnswer, Box<RawException>> {
    let setup = &operations.calls.generation;
    let model = request.model.unwrap_or_default();
    // from_value, since a byte decode into the untagged Field fails on every float under arbitrary_precision
    let optional_params: BedrockParams = serde_json::to_value(request.optional_params)
        .and_then(serde_json::from_value)
        .map_err(|error| raised(500, &error.to_string(), model))?;
    // bedrock_bearer_token: the call's own key first, then the secret named AWS_BEARER_TOKEN_BEDROCK
    let bearer = if request.api_key.is_some() {
        None
    } else {
        let answer = setup.secrets.secret_str(BEARER_TOKEN_NAME).await;
        looked_up(answer, request.model, "bedrock")?
    };
    let endpoints = &setup.bedrock_endpoints;
    let operation = GenerateOperation {
        model: request.model,
        prompt: request.prompt,
        optional_params,
        extra_headers: None,
        api_base: request.api_base,
        api_key: request.api_key,
        timeout: Some(request.timeout),
        aimg_generation: request.asynchronous,
        environment: ImageEnvironment {
            region_name: endpoints.aws_region_name.as_deref(),
            region: endpoints.aws_region.as_deref(),
            session_region: endpoints.session_region.as_deref(),
            runtime_endpoint: endpoints.aws_bedrock_runtime_endpoint.as_deref(),
            bearer_token: bearer.as_ref(),
        },
        now: SystemTime::now(),
        created: now_seconds(),
    };
    dispatched(operations, operation, model, logging).await
}

// B634's dispatch with the pooled client, whose image answer becomes the branch's ImageResponse
async fn dispatched(
    operations: &RouteImageOperations<'_>,
    operation: GenerateOperation<'_>,
    model: &str,
    logging: &mut LoggingState,
) -> Result<BranchAnswer, Box<RawException>> {
    let mut log = LogContext {
        state: logging,
        env: &ServerProcessor::env(&operations.calls.executor.redactor),
    };
    // the leaf's future nests too deep for the route's own future to hold inline
    let result = Box::pin(dispatch(
        OperationRequest::BedrockImage(BedrockImageRequest),
        BedrockImageOperation::Generate(operation),
        &operations.calls.generation.aws_credentials,
        Transport {
            factory: &operations.calls.executor.client,
            supplied: None,
        },
        &mut log,
    ))
    .await
    .map_err(|error| failed(&error, model))?;
    branch_answer(result, model)
}

// the leaf's model response stands in for the ImageResponse the handler fills: its created stamp and base64 images
fn branch_answer(result: OperationResult, model: &str) -> Result<BranchAnswer, Box<RawException>> {
    let OperationResult::BedrockImage(BedrockImageResult::Generate(generated)) = result else {
        let message = "the Bedrock image leaf answered another operation";
        return Err(raised(500, message, model));
    };
    let response = ImageResponse {
        created: generated.created.unwrap_or_default(),
        data: Some(
            generated
                .data
                .into_iter()
                .map(|image| ImageData {
                    b64_json: Some(image.b64_json),
                    revised_prompt: None,
                    url: None,
                })
                .collect(),
        ),
        usage: None,
    };
    Ok(BranchAnswer {
        response,
        hidden_model: None,
    })
}

// a provider answer keeps its status and the BedrockError message; everything else is the 500 LiteLLM wraps it in
fn failed(error: &BedrockImageError, model: &str) -> Box<RawException> {
    if let BedrockImageError::Generate(ImageCallError::Provider {
        status,
        error: provider,
    }) = error
    {
        return raised(*status, &provider.error.message, model);
    }
    raised(error.status().unwrap_or(500), &error.to_string(), model)
}

fn raised(status: u16, message: &str, model: &str) -> Box<RawException> {
    Box::new(provider_failure(
        status,
        message,
        model,
        "bedrock",
        "BedrockError",
    ))
}
