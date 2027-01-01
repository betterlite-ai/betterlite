use super::catalog::CompletionCatalog;
use super::http::headers::{ExtraHeaders, ScopedHeaders};
use super::{TransportRequest, Value, map_extra_body_params};
use crate::chat::deployment::request_params::merged_request;
use crate::fireworks_ai_chat_params::supported::accepts_text_param;
use crate::openai_base_config::{CatalogCapabilities, Object};
use crate::reasoning_models::DropParams;
use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_context::non_default_params::{
    Params,
    extra_body::{ProviderSpecificRequest as Extras, add_provider_specific_params},
    filters::{Endpoint, get_non_default_params, get_standard_openai_params, non_default_kwargs},
    names::DEFAULT_CHAT_COMPLETION_PARAMS as STANDARD,
    pre_process::{PreProcessRequest, PreProcessed, base_pre_process_params},
};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::params::{ParameterError, classification::CHAT_STANDARD_PARAMETER_NAMES};
use betterlite_models::{
    call_helpers::drop_params::normalize_drop_params, catalog::ModelCatalog, decisions::Json,
};
use betterlite_paths::paths::{Document, PathLimits, delete::remove};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use std::{collections::BTreeSet, fmt};

mod mapping;
pub mod prepared;

use super::failure::PreparationError as Error;
use super::failure::{CompletionFailure, INTERNAL_ERROR};
use crate::agent_and_diffusion_hosts::inception_fim::{SUPPORTED_PARAMS as FIM_PARAMS, resolve};
use crate::chat::StreamOptions;
use crate::chat::deployment::ChatDeployment;
use crate::text_completion_policy::SUPPORTED_PARAMS as TEXT_PARAMS;
use crate::text_completion_request::{CONTROL_PARAMS, CUSTOM_PROMPT_PARAMS};
use crate::text_completion_request::{CompletionPrompt, CompletionRequest, PromptRefusal};
use prepared::PreparedOptions;

const MISSING_PROMPT: &str =
    "Unmapped prompt format. The prompt must be a string, a list of strings or token ids.";

const INVALID_REQUEST_ERROR: &str = "invalid_request_error";
pub(super) const INVALID_TYPE: Option<&str> = Some(INVALID_REQUEST_ERROR);

// getattr(e, "type", "None") in the completion route: UnsupportedParamsError sets no type, and param keeps APIError's class default None
pub(super) const UNSET_TYPE: &str = "None";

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

// Preserve insertion order inside header dictionaries across both typed boundaries.
pub(super) fn convert<T, S>(data: &S) -> Result<T, CompletionFailure>
where
    T: DeserializeOwned,
    S: Serialize,
{
    serde_json::to_vec(data)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(|error| CompletionFailure::new(400, INVALID_TYPE, error.to_string()))
}

pub struct Parameters<'call> {
    pub provider: ProviderId,
    pub base_model: Option<&'call str>,
    pub model: &'call str,
    pub supported: Vec<String>,
    pub capabilities: &'call ModelCatalog,
    pub catalog: &'call CatalogCapabilities,
    pub global_drop_params: bool,
    pub defaults: DeploymentDropPolicy,
}

pub(crate) fn usage<'de, D>(de: D) -> Result<Option<StreamOptions>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct View {
        stream_options: Option<Usage>,
    }
    #[derive(Deserialize)]
    struct Usage {
        include_usage: Option<bool>,
    }
    let options = View::deserialize(de)?.stream_options;
    Ok(options.map(|Usage { include_usage }| StreamOptions { include_usage }))
}

pub(super) async fn provider_options(
    deployment: &ChatDeployment,
    request: &CompletionRequest,
    streamed: bool,
    (model, provider): (&str, ProviderId),
    (catalog, sets): (&ModelCatalog, &CompletionCatalog),
) -> Result<PreparedOptions, Error> {
    // Only deployment defaults come from chat. Text accepts integer logprobs and token prompts.
    let empty = serde_json::from_str(r#"{"messages":[]}"#)
        .map_err(|error| CompletionFailure::new(400, INVALID_TYPE, error.to_string()))?;
    let mut params: Params = convert(&merged_request(deployment, &empty))?;
    params.retain(|name, _| !matches!(name.as_str(), "stream" | "messages"));
    let bytes = |item: &Value| item.as_str().map_or(usize::MAX, str::len);
    for key in LISTS {
        if let Some(Value::Array(items)) = request.passthrough.get(key) {
            check_size(key, items.iter().map(bytes))?;
        }
    }
    params.extend(convert::<Params, _>(request)?);
    for key in CONTROL_PARAMS.into_iter().chain(CUSTOM_PROMPT_PARAMS) {
        params.remove(key);
    }
    if streamed {
        params.insert("stream".to_owned(), JsonValue::Bool(true));
    }
    let fields = &request.passthrough;
    let direct = fields.get("base_model").and_then(Value::as_str);
    let preparation = Parameters {
        model,
        provider,
        base_model: direct.or_else(|| match &deployment.base_model {
            Some(Json::Text(name)) => Some(name.as_str()),
            Some(_) | None => fields.get("model_info")?.get("base_model")?.as_str(),
        }),
        supported: Vec::new(),
        capabilities: catalog,
        catalog: &CatalogCapabilities {
            chat_models: sets.chat_models.clone(),
            text_models: sets.text_models.clone(),
        },
        defaults: deployment.drop_policy.clone(),
        global_drop_params: deployment.global_drop_params,
    };
    let headers = (&request.scoped_headers, request.extra_headers.as_ref());
    prepare(preparation, params, headers).await
}

#[must_use]
pub fn accepts(name: &str) -> bool {
    const OPTIONS: &str = "best_of echo suffix base_model model_info max_retries additional_drop_params allowed_openai_params \
            drop_params extra_body extra_headers headers extra_query provider_specific_header \
            provider_affinity_header session_id litellm_session_id litellm_metadata";
    CHAT_STANDARD_PARAMETER_NAMES.contains(&name)
        || accepts_text_param(name)
        || OPTIONS.split_whitespace().any(|key| key == name)
}

pub const LISTS: [&str; 2] = ["additional_drop_params", "allowed_openai_params"];
pub fn check_size<I>(name: &str, mut lengths: I) -> Result<(), CompletionFailure>
where
    I: ExactSizeIterator<Item = usize>,
{
    let max_bytes = TransportLimits::DEFAULT.header_bytes;
    if lengths.len() > 256 || lengths.try_fold(max_bytes, usize::checked_sub).is_none() {
        let message = format!("{name} exceeds 256 entries or 64 KiB");
        return Err(CompletionFailure::new(400, INVALID_TYPE, message));
    }
    Ok(())
}

pub async fn prepare(
    mut config: Parameters<'_>,
    mut fields: Params,
    (scoped, extra): (&ScopedHeaders, Option<&ExtraHeaders>),
) -> Result<PreparedOptions, Error> {
    let provider = <&str>::from(config.provider);
    let requested = mapping::names(&fields, "additional_drop_params")?;
    let defaults = &config.defaults.additional_drop_params;
    let paths = requested.as_ref().unwrap_or(defaults);
    check_size("additional_drop_params", paths.iter().map(String::len))?;
    let allowed = mapping::names(&fields, "allowed_openai_params")?.unwrap_or_default();
    let flag: Option<Json> = convert(&fields.get("drop_params"))?;
    let drop_params = DropParams {
        global: config.global_drop_params,
        request: normalize_drop_params(flag.as_ref())
            .or(config.defaults.drop_params)
            .unwrap_or(false),
    };
    let processed = preprocess(&mut fields, provider, paths);
    let input = processed.non_default_params;
    let mapped = config.map(input, drop_params, &allowed).await?;
    let specific = Extras {
        passed_params: &processed.passed_params,
        custom_llm_provider: provider,
        openai_params: &STANDARD.split_whitespace().collect::<Vec<_>>(),
        additional_drop_params: paths,
    };
    let mut params = filtered(mapped, &specific)?;
    if config.provider == ProviderId::FireworksAi {
        params = map_extra_body_params(&mut config.capabilities, config.model, &params).await;
    }
    let headers = scoped.prepare(extra, &fields, provider)?;
    Ok(PreparedOptions { params, headers })
}

fn preprocess(params: &mut Params, provider: &str, paths: &[String]) -> PreProcessed {
    params.retain(|name, _| !matches!(name.as_str(), "engine" | "prompt_cache_retention"));
    let request = PreProcessRequest {
        passed_params: &get_non_default_params(&get_standard_openai_params(params)),
        special_params: &non_default_kwargs(params, Endpoint::Completion),
        custom_llm_provider: provider,
        additional_drop_params: paths,
        provider_config: None,
    };
    base_pre_process_params(&request, STANDARD, &["messages", "extra_headers"])
}

fn filtered(mapped: Params, specific: &Extras<'_>) -> Result<Object, CompletionFailure> {
    let options = add_provider_specific_params(mapped, specific)
        .map_err(|error| CompletionFailure::new(400, INVALID_TYPE, error.to_string()))?;
    let limits = PathLimits {
        max_path_bytes: 512,
        max_depth: 32,
        max_selectors: 32,
        max_visits: 4096,
    };
    let nested = specific
        .additional_drop_params
        .iter()
        .filter(|path| path.contains(['.', '[']))
        .collect::<BTreeSet<_>>();
    let invalid =
        |error: serde_json::Error| CompletionFailure::new(400, INVALID_TYPE, error.to_string());
    let bytes = serde_json::to_vec(&options).map_err(invalid)?;
    if bytes.len().saturating_mul(nested.len()) > TransportLimits::DEFAULT.body_bytes {
        let message = "additional_drop_params exceeds the nested deletion budget".to_owned();
        return Err(CompletionFailure::new(400, INVALID_TYPE, message));
    }
    let mut document: Document = serde_json::from_slice(&bytes).map_err(invalid)?;
    for path in nested {
        document = remove(&limits, &document, path)
            .map_err(|error| CompletionFailure::new(400, INVALID_TYPE, error.to_string()))?;
    }
    let mut output: Object = serde_json::from_value(document.json).map_err(invalid)?;
    output.retain(|name, value| {
        name != "extra_body" || value.as_object().is_none_or(|body| !body.is_empty())
    });
    Ok(output)
}

impl fmt::Debug for CompletionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionRequest").finish_non_exhaustive()
    }
}

fn refusal(error: ParameterError) -> Error {
    if matches!(error, ParameterError::Unsupported { .. }) {
        return Error::Unsupported(error);
    }
    Error::Request(CompletionFailure::new(400, INVALID_TYPE, error.to_string()))
}
