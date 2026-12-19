use std::collections::BTreeMap;

use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_openai::hosted_vllm;
use betterlite_openai::local_servers::{docker_model_runner, oobabooga};
use betterlite_prompts::arguments::json::Object;

use crate::operation::{ChatOperation, OperationError};
use crate::prepared::deployment::Deployment;
use crate::self_hosted_dispatch::SelfHosted;

use super::super::{flatten_extra, raised};

// The call's body as the member's own transforms build it.
pub(super) fn chat_body(
    member: SelfHosted,
    deployment: &Deployment,
    operation: &ChatOperation,
    optional: &Object,
) -> Result<Object, OperationError> {
    if member == SelfHosted::Oobabooga {
        return oobabooga::completion_body(
            &deployment.model,
            &operation.request.messages,
            optional,
            &RefuseDownloads,
        )
        .map_err(|error| raised(None, error.to_string()));
    }
    let messages = transform_messages(member, deployment, operation)?;
    let environment = BTreeMap::new();
    let mut body = ChatContent {
        model: &deployment.model,
        messages: &messages,
        optional_params: optional,
        provider: Some(member.slug()),
        api_base: None,
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &environment,
        downloads: &RefuseDownloads,
    }
    .transform(Mode::Sync)
    .map_err(|error| raised(Some(error.status_code()), error.to_string()))?
    .to_body()
    .map_err(|error| raised(Some(error.status_code()), error.to_string()))?;
    flatten_extra(&mut body)?;
    Ok(body)
}

// hosted_vllm and docker_model_runner override _transform_messages; the other members use the request's own list
fn transform_messages(
    member: SelfHosted,
    deployment: &Deployment,
    operation: &ChatOperation,
) -> Result<Vec<ChatMessage>, OperationError> {
    if member == SelfHosted::HostedVllm {
        return hosted_vllm::chat::messages::transform_messages(
            &deployment.model,
            &operation.request.messages,
            &RefuseDownloads,
        )
        .map_err(|error| raised(None, error.to_string()));
    }
    if member == SelfHosted::DockerModelRunner {
        return docker_model_runner::transform_messages(
            &deployment.model,
            &operation.request.messages,
            &RefuseDownloads,
        )
        .map_err(|error| raised(None, error.to_string()));
    }
    Ok(operation.request.messages.clone())
}
