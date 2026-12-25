use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_context::non_default_params::names::PROVIDER_UNVALIDATED_PARAMS;
use serde_json::Value;

use super::failure::{CompletionFailure, INTERNAL_ERROR};
use crate::agent_and_diffusion_hosts::inception_fim::{SUPPORTED_PARAMS as FIM_PARAMS, resolve};
use crate::chat::deployment::ChatDeployment;
use crate::text_completion_policy::SUPPORTED_PARAMS as TEXT_PARAMS;
use crate::text_completion_request::extra_body::EXTRA_BODY_PARAMS;
use crate::text_completion_request::{CompletionPrompt, CompletionRequest, PromptRefusal};
use crate::text_completion_transport::call::TextCompletionRequest as TransportRequest;

const MISSING_PROMPT: &str =
    "Unmapped prompt format. The prompt must be a string, a list of strings or token ids.";

const INVALID_REQUEST_ERROR: &str = "invalid_request_error";

// getattr(e, "type", "None") in the completion route: UnsupportedParamsError sets no type, and param keeps APIError's class default None
const UNSET_TYPE: &str = "None";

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

// main.py's inception branch moves the call to the FIM base with its own key, and get_optional_params keeps only the FIM options
pub(super) fn fim_request(
    built: &mut TransportRequest,
    request: &CompletionRequest,
    deployment: &ChatDeployment,
    agent_hosts: &Settings,
) -> Result<(), CompletionFailure> {
    // text_completion takes token ids only for the openai, azure and codestral text providers
    if let CompletionPrompt::Tokens(_) | CompletionPrompt::TokenLists(_) = request.prompt {
        let message = String::from(MISSING_PROMPT);
        return Err(CompletionFailure::new(500, None, message));
    }
    check_params(built, request, deployment)?;
    // _get_non_default_params leaves out every param additional_drop_params names, so none of them is mapped or sent
    let additional = &deployment.drop_policy.additional_drop_params;
    let named = |name: &str| additional.iter().any(|drop| drop == name);
    built
        .optional_params
        .retain(|name, _| FIM_PARAMS.contains(&name.as_str()) && !named(name));
    // text_completion passes a suffix on, InceptionTextCompletionConfig writes max_completion_tokens over max_tokens, and add_provider_specific_params_to_optional_params keeps a guided param top-level, since text-completion-inception is not in openai_compatible_providers
    for (name, value) in &request.passthrough {
        if value.is_null() || named(name) {
            continue;
        }
        let target = match name.as_str() {
            "suffix" => "suffix",
            "max_completion_tokens" => "max_tokens",
            guided if EXTRA_BODY_PARAMS.contains(&guided) => guided,
            _ => continue,
        };
        built
            .optional_params
            .insert(String::from(target), value.clone());
    }
    resolve(built, agent_hosts).map_err(|error| {
        CompletionFailure::new(400, Some(INVALID_REQUEST_ERROR), error.to_string())
    })
}

// _check_valid_arg over the text params the call set, in get_optional_params' own argument order, unless drop_params is on
fn check_params(
    built: &TransportRequest,
    request: &CompletionRequest,
    deployment: &ChatDeployment,
) -> Result<(), CompletionFailure> {
    let call_drop = request
        .passthrough
        .get("drop_params")
        .and_then(Value::as_bool);
    if deployment.global_drop_params
        || call_drop.or(deployment.drop_policy.drop_params) == Some(true)
    {
        return Ok(());
    }
    let additional = &deployment.drop_policy.additional_drop_params;
    let mut refused = Vec::new();
    for name in TEXT_PARAMS {
        let Some(value) = built.optional_params.get(name) else {
            continue;
        };
        // langchain sends n=1 as a default, so the check lets it through
        let default_count = name == "n" && value.as_i64() == Some(1);
        // extra_headers never reaches get_optional_params, and additional_drop_params leaves the call before _check_valid_arg
        let unvalidated = PROVIDER_UNVALIDATED_PARAMS.contains(&name) || name == "extra_headers";
        let dropped = additional.iter().any(|drop| drop == name);
        if FIM_PARAMS.contains(&name) || unvalidated || dropped || default_count {
            continue;
        }
        refused.push(format!("'{name}'"));
    }
    if refused.is_empty() {
        return Ok(());
    }
    let listed = refused.join(", ");
    let model = built.model.as_deref().unwrap_or_default();
    Err(CompletionFailure::new(
        400,
        Some(UNSET_TYPE),
        format!(
            "litellm.UnsupportedParamsError: text-completion-inception does not support parameters: [{listed}], for model={model}. To drop these, set `litellm.drop_params=True` or for proxy:\n\n`litellm_settings:\n drop_params: true`\n. \n If you want to use these params dynamically send allowed_openai_params=[{listed}] in your request."
        ),
    ))
}
