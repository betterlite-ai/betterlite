use super::http::headers::attach;
use crate::fireworks_ai_text_completion::extra_body::map_extra_body_params;
use crate::openai_base_config::{CatalogCapabilities, Object};
use crate::reasoning_models::DropParams;
use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_context::non_default_params::{
    Params,
    extra_body::{ProviderSpecificRequest, add_provider_specific_params},
    filters::{Endpoint, get_non_default_params, get_standard_openai_params, non_default_kwargs},
    names::DEFAULT_CHAT_COMPLETION_PARAMS as STANDARD,
    pre_process::{PreProcessRequest, base_pre_process_params},
};
use betterlite_models::params::{ParameterError, classification::CHAT_STANDARD_PARAMETER_NAMES};
use betterlite_models::{
    call_helpers::drop_params::normalize_drop_params, catalog::ModelCatalog, decisions::Json,
};
use betterlite_paths::paths::{Document, PathLimits, delete::remove};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt::Display;

mod mapping;

use super::failure::{CompletionFailure, INTERNAL_ERROR};
use crate::agent_and_diffusion_hosts::inception_fim::resolve;
use crate::chat::StreamOptions;
use crate::chat::deployment::ChatDeployment;
use crate::text_completion_request::CompletionRequestError;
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
        optional_params: Object::new(),
        headers: None,
        acompletion: true,
    })
}

// main.py's inception branch moves the call to the FIM base with its own key, and get_optional_params keeps only the FIM options
pub(super) fn fim_request(
    built: &mut TransportRequest,
    request: &CompletionRequest,
    agent_hosts: &Settings,
) -> Result<(), CompletionFailure> {
    // text_completion takes token ids only for the openai, azure and codestral text providers
    if let CompletionPrompt::Tokens(_) | CompletionPrompt::TokenLists(_) = request.prompt {
        let message = String::from(MISSING_PROMPT);
        return Err(CompletionFailure::new(500, None, message));
    }
    resolve(built, agent_hosts).map_err(|error| {
        CompletionFailure::new(400, Some(INVALID_REQUEST_ERROR), error.to_string())
    })
}

pub(super) fn invalid<E: Display>(source: E) -> CompletionFailure {
    CompletionFailure::new(
        400,
        Some(INVALID_REQUEST_ERROR),
        format!("invalid text completion parameters: {source}"),
    )
}

// Preserve insertion order inside header dictionaries across both typed boundaries.
pub(super) fn convert<T: DeserializeOwned, S: Serialize>(
    source: &S,
) -> Result<T, CompletionFailure> {
    serde_json::to_vec(source)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(invalid)
}

pub struct Parameters<'call> {
    pub provider: &'call str,
    pub model: &'call str,
    pub supported: Vec<String>,
    pub capabilities: &'call ModelCatalog,
    pub catalog: &'call CatalogCapabilities,
    pub global_drop_params: bool,
    pub defaults: DeploymentDropPolicy,
}

#[derive(Deserialize)]
struct Controls {
    drop_params: Option<Json>,
    allowed_openai_params: Option<Vec<String>>,
    additional_drop_params: Option<Vec<String>>,
}

impl CompletionRequest {
    pub(crate) fn read_usage(&mut self) -> Result<(), CompletionRequestError> {
        #[derive(Deserialize)]
        struct Usage {
            include_usage: Option<bool>,
        }
        let options = self.passthrough.get("stream_options");
        if let Some(value) = options.filter(|entry| !entry.is_null()) {
            let usage = Usage::deserialize(value)
                .map_err(|source| CompletionRequestError::Body { source })?;
            self.stream_options = Some(StreamOptions {
                include_usage: usage.include_usage,
            });
        }
        Ok(())
    }

    #[must_use]
    pub fn accepts(name: &str) -> bool {
        const OPTIONS: &str = "suffix max_retries additional_drop_params allowed_openai_params \
            drop_params extra_body extra_headers headers extra_query provider_specific_header \
            provider_affinity_header session_id litellm_session_id litellm_metadata";
        CHAT_STANDARD_PARAMETER_NAMES.contains(&name)
            || EXTRA_BODY_PARAMS.contains(&name)
            || OPTIONS.split_whitespace().any(|key| key == name)
    }
}

impl Parameters<'_> {
    pub async fn prepare(mut self, mut params: Params) -> Result<Object, CompletionFailure> {
        let controls: Controls = convert(&params)?;
        let paths = controls
            .additional_drop_params
            .as_deref()
            .unwrap_or(&self.defaults.additional_drop_params);
        let drop_params = DropParams {
            global: self.global_drop_params,
            request: normalize_drop_params(controls.drop_params.as_ref())
                .or(self.defaults.drop_params)
                .unwrap_or(false),
        };
        let headers = params.remove("extra_headers");
        params.remove("engine");
        params.remove("prompt_cache_retention");
        let request = PreProcessRequest {
            passed_params: &get_non_default_params(&get_standard_openai_params(&params)),
            special_params: &non_default_kwargs(&params, Endpoint::Completion),
            custom_llm_provider: self.provider,
            additional_drop_params: paths,
            provider_config: None,
        };
        let processed = base_pre_process_params(&request, STANDARD, &["messages"]);
        let allowed = controls.allowed_openai_params.unwrap_or_default();
        let input = processed.non_default_params;
        let mapped = self.map(input, drop_params, &allowed).await?;
        let specific = ProviderSpecificRequest {
            passed_params: &processed.passed_params,
            custom_llm_provider: self.provider,
            openai_params: &STANDARD.split_whitespace().collect::<Vec<_>>(),
            additional_drop_params: paths,
        };
        let mut output = filtered(mapped, &specific)?;
        if self.provider == "fireworks_ai" {
            output = map_extra_body_params(&mut self.capabilities, self.model, &output).await;
        }
        attach(&params, headers.as_ref(), self.provider, &mut output)?;
        Ok(output)
    }
}

fn filtered(
    mapped: Params,
    request: &ProviderSpecificRequest<'_>,
) -> Result<Object, CompletionFailure> {
    let options = add_provider_specific_params(mapped, request).map_err(invalid)?;
    let paths = request.additional_drop_params;
    let limits = PathLimits {
        max_path_bytes: 512,
        max_depth: 32,
        max_selectors: 32,
        max_visits: 4096,
    };
    let mut document = Document {
        json: serde_json::to_value(options).map_err(invalid)?,
    };
    for path in paths.iter().filter(|path| path.contains(['.', '['])) {
        document = remove(&limits, &document, path).map_err(invalid)?;
    }
    let mut output: Object = serde_json::from_value(document.json).map_err(invalid)?;
    output.retain(|name, value| {
        name != "extra_body" || value.as_object().is_none_or(|body| !body.is_empty())
    });
    Ok(output)
}

fn refusal(error: ParameterError, provider: &str) -> CompletionFailure {
    let ParameterError::Unsupported { model, mut names } = error else {
        return invalid(error);
    };
    let order = CHAT_STANDARD_PARAMETER_NAMES;
    names.sort_by_key(|name| order.iter().position(|key| *key == name));
    let listed = format!("'{}'", names.join("', '"));
    CompletionFailure::new(
        400,
        Some(UNSET_TYPE),
        format!(
            "litellm.UnsupportedParamsError: {provider} does not support parameters: [{listed}], for model={model}. To drop these, set `litellm.drop_params=True` or for proxy:\n\n`litellm_settings:\n drop_params: true`\n. \n If you want to use these params dynamically send allowed_openai_params=[{listed}] in your request."
        ),
    )
}
