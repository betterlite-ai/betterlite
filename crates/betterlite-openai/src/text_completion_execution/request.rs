use betterlite_config::sections::agent_host_settings::Settings;

use super::failure::{CompletionFailure, INTERNAL_ERROR};
use crate::agent_and_diffusion_hosts::inception_fim::resolve;
use crate::chat::deployment::ChatDeployment;
use crate::text_completion_request::{CompletionPrompt, CompletionRequest, PromptRefusal};
use crate::text_completion_transport::call::TextCompletionRequest as TransportRequest;

const MISSING_PROMPT: &str =
    "Unmapped prompt format. The prompt must be a string, a list of strings or token ids.";

const INVALID_REQUEST_ERROR: &str = "invalid_request_error";

// the prompt dispatch builds the messages the OpenAI handler transforms into the provider prompt
pub(super) fn transport_request(
    deployment: &ChatDeployment,
    request: &CompletionRequest,
    model: &str,
) -> Result<TransportRequest, CompletionFailure> {
    let Some(messages) = request.prompt.messages() else {
        let message = String::from(MISSING_PROMPT);
        // main.py's own "Unmapped prompt format" Exception is the APIConnectionError shape; the empty list is the client's 400
        let empty = matches!(&request.prompt, CompletionPrompt::Empty);
        let error_type = match request.prompt.refusal() {
            Some(PromptRefusal::Unreadable) => Some(INTERNAL_ERROR),
            Some(PromptRefusal::Unmapped) | None => empty.then_some(INVALID_REQUEST_ERROR),
        };
        let status = if empty { 400 } else { 500 };
        return Err(CompletionFailure::new(status, error_type, message));
    };
    Ok(TransportRequest {
        model: Some(model.to_owned()),
        messages: Some(messages),
        api_key: deployment.api_key.clone(),
        api_base: Some(deployment.api_base.clone()),
        // a body timeout is the completion call's deadline; the deployment's applies only when the body names none
        timeout: request.timeout.unwrap_or(deployment.timeout_seconds),
        // main.py's text dispatch leaves the handler's organization at None, so no openai-organization header is sent
        organization: None,
        optional_params: request.optional_params().map_err(|error| {
            CompletionFailure::new(400, Some(INVALID_REQUEST_ERROR), error.to_string())
        })?,
        headers: None,
        acompletion: true,
    })
}

// text_completion passes on a suffix it was given, and main.py's inception branch moves the call to the FIM base with its own key and options
pub(super) fn fim_request(
    built: &mut TransportRequest,
    request: &CompletionRequest,
    agent_hosts: &Settings,
) -> Result<(), CompletionFailure> {
    if let Some(suffix) = request
        .passthrough
        .get("suffix")
        .filter(|value| !value.is_null())
    {
        built
            .optional_params
            .insert(String::from("suffix"), suffix.clone());
    }
    resolve(built, agent_hosts).map_err(|error| {
        CompletionFailure::new(400, Some(INVALID_REQUEST_ERROR), error.to_string())
    })
}
