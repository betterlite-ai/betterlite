pub(in crate::router_call::endpoints) mod bounds;
mod mapping;
use super::fields::{argument, header_values, opt_text, take_map};
use super::{EndpointError, GenericError, Json, RequestMap, convert};
use crate::completion::ports::SessionTimeouts;
use crate::moderation::convert::{SettingsWire, TextArguments, TextCallWire};
use crate::moderation::session::TextSession;
use betterlite_context::non_default_params::{
    Params,
    filters::{Endpoint, get_non_default_params, get_standard_openai_params, non_default_kwargs},
    pre_process::{PreProcessOptions, PreProcessRequest, pre_process_non_default_params},
};
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_core::message_utilities::small_helpers::should_run_mock_completion;
use betterlite_models::headers::{
    affinity::{AffinityParams, add_provider_affinity_header},
    provider_specific::{ProviderSpecificHeader, provider_specific_headers},
};
use betterlite_openai::agent_and_diffusion_hosts::inception_fim::SUPPORTED_PARAMS as FIM;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS;
use betterlite_sdk::completion_request::{
    call::PreparedTimeout,
    ports::{CompletionTimeout as _, TimeoutRequest},
};
use serde_json::Number;

const MOCK_OPTIONS: [&str; 3] = ["mock_response", "mock_tool_calls", "mock_timeout"];

// The chat fallback needs the original user message to apply the system prompt once.
pub(super) fn project_prompt(args: &mut RequestMap) -> Result<Option<Vec<Json>>, GenericError> {
    let system = opt_text(args, "litellm_system_prompt")?;
    let supports_system = match args.shift_remove("supports_system_message") {
        None | Some(Json::Null) => true,
        Some(Json::Bool(supports)) => supports,
        Some(_) => return Err(argument("supports_system_message", "a boolean")),
    };
    let Some(system) = system.filter(|prompt| !prompt.is_empty()) else {
        return Ok(None);
    };
    let Some(Json::Text(prompt)) = args.get("prompt") else {
        return Ok(None);
    };

    let provider_prompt = if supports_system {
        Json::List(vec![Json::Text(system), Json::Text(prompt.clone())])
    } else {
        Json::Text(format!("{system} {prompt}"))
    };
    let original = Json::Object(RequestMap::from([
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::Text(prompt.clone())),
    ]));
    args.insert("prompt".to_owned(), provider_prompt);
    Ok(Some(vec![original]))
}

pub(in crate::router_call::endpoints) async fn prepare(
    mut args: RequestMap,
    session: &TextSession,
) -> Result<TextCallWire, GenericError> {
    bounds::check_text_options(&args)?;
    let timeout = args.shift_remove("timeout");
    let mut arguments: TextArguments = convert(&args)?;
    let model = arguments.model.as_deref().unwrap_or_default();
    if !model.contains('/') {
        arguments
            .custom_llm_provider
            .get_or_insert_with(|| "openai".to_owned());
    }
    let (prefix, bare) = model.split_once('/').unwrap_or(("openai", model));
    let provider = match arguments.custom_llm_provider.as_deref().unwrap_or(prefix) {
        "openai" if !session.capabilities.chat_models.contains(bare) => "text-completion-openai",
        other => other,
    };
    let fields = &mut arguments.extra;
    arguments.timeout = deadline(timeout.as_ref(), fields, provider)?;
    let (mut filtered, mut options) =
        filter(fields, provider, bare, session, &mut arguments.stream).await?;
    let headers = request_headers(fields, provider)?;
    carry_mocks(fields, &mut filtered);
    if !headers.is_empty() {
        // The shared completion request and JSON object maps both sort header names.
        options.insert("extra_headers".to_owned(), convert(&headers)?);
    }
    arguments.extra = filtered;
    arguments.provider_options = options;
    Ok(TextCallWire {
        arguments,
        settings: SettingsWire::default(),
    })
}

fn carry_mocks(fields: &mut RequestMap, filtered: &mut RequestMap) {
    let [response, tools, timeout] = MOCK_OPTIONS.map(|key| fields.get(key).unwrap_or(&Json::Null));
    if should_run_mock_completion(response, tools, timeout) {
        for key in MOCK_OPTIONS {
            if let Some(value) = fields.shift_remove(key) {
                filtered.insert(key.to_owned(), value);
            }
        }
    }
}

fn deadline(
    timeout: Option<&Json>,
    fields: &RequestMap,
    provider: &str,
) -> Result<Option<f64>, GenericError> {
    let selected = timeout
        .filter(|value| !matches!(value, Json::Null))
        .or_else(|| fields.get("request_timeout"))
        .filter(|value| !matches!(value, Json::Object(phases) if phases.get("read") == Some(&Json::Null)));
    let request = TimeoutRequest {
        model_timeout: selected,
        timeout: None,
        request_timeout: None,
        configured_request_timeout: None,
        custom_llm_provider: provider,
    };
    match SessionTimeouts
        .resolve(&request)
        .map_err(EndpointError::Invalid)?
    {
        PreparedTimeout::Seconds(seconds) => Ok(Some(seconds)),
        PreparedTimeout::Phases(phases) => Ok(phases.read),
    }
}

fn request_headers(
    fields: &mut RequestMap,
    provider: &str,
) -> Result<Vec<(String, String)>, GenericError> {
    let mut headers = take_map(fields, "headers")?.unwrap_or_default();
    headers.extend(take_map(fields, "extra_headers")?.unwrap_or_default());
    if let Some(scoped) = fields
        .shift_remove("provider_specific_header")
        .filter(|value| !matches!(value, Json::Null))
    {
        let entries: Vec<ProviderSpecificHeader> = if matches!(scoped, Json::Object(_)) {
            vec![convert(&scoped)?]
        } else {
            convert(&scoped)?
        };
        for (name, value) in provider_specific_headers(Some(&entries), Some(provider)) {
            headers.insert(name, Json::Text(value));
        }
    }
    let merged = header_values(headers, "extra_headers")?;
    if !fields.contains_key("provider_affinity_header") {
        return Ok(merged.into_iter().collect());
    }
    let affinity: AffinityParams = convert(fields)?;
    let combined =
        add_provider_affinity_header(&merged, &affinity).map_err(EndpointError::Invalid)?;
    let checked = header_values(convert(&combined)?, "extra_headers")?;
    Ok(checked.into_iter().collect())
}

async fn filter(
    fields: &mut RequestMap,
    provider: &str,
    model: &str,
    session: &TextSession,
    stream: &mut Option<bool>,
) -> Result<(RequestMap, Object), GenericError> {
    fields.shift_remove("engine");
    fields.shift_remove("prompt_cache_retention");
    let paths = names(fields, "additional_drop_params")?;
    if paths.iter().any(|name| name == "stream") {
        *stream = None;
    }
    set_retries(fields);
    let mut params: Params = convert(fields)?;
    params.remove("extra_headers");
    let standard = get_non_default_params(&get_standard_openai_params(&params));
    let special = non_default_kwargs(&params, Endpoint::Completion);
    let request = PreProcessRequest {
        passed_params: &standard,
        special_params: &special,
        custom_llm_provider: provider,
        additional_drop_params: &paths,
        provider_config: None,
    };
    let options = PreProcessOptions {
        remove_sensitive_keys: false,
        add_provider_specific_params: true,
    };
    let processed =
        pre_process_non_default_params(&request, options).map_err(EndpointError::Invalid)?;
    let (input, mut rest): (Params, Params) = processed
        .into_iter()
        .partition(|(key, _)| standard.contains_key(key));
    rest.extend(mapping::map(input, fields, provider, model, session).await?);
    let filtered = apply_nested_drop_params(rest, &paths).map_err(EndpointError::Invalid)?;
    split_options(filtered, provider)
}

fn split_options(
    mut filtered: Params,
    provider: &str,
) -> Result<(RequestMap, Object), GenericError> {
    let typed = if provider == "text-completion-inception" {
        FIM
    } else {
        &SUPPORTED_PARAMS
    };
    let options: Params = filtered
        .extract_if(.., |key, _| !typed.contains(&key.as_str()))
        .collect();
    let mut passthrough: Object = convert(&options)?;
    passthrough.retain(|name, value| {
        name != "extra_body" || value.as_object().is_none_or(|body| !body.is_empty())
    });
    Ok((convert(&filtered)?, passthrough))
}

fn names(fields: &RequestMap, key: &str) -> Result<Vec<String>, GenericError> {
    match fields.get(key) {
        None | Some(Json::Null) => Ok(Vec::new()),
        Some(value) => convert(value),
    }
}

fn set_retries(fields: &mut RequestMap) {
    let routed = ["metadata", "litellm_metadata"].into_iter().any(|name| {
        matches!(fields.get(name), Some(Json::Object(data)) if data.contains_key("model_group"))
    });
    let retries = fields.shift_remove("num_retries");
    if routed {
        fields.insert("max_retries".to_owned(), Json::Number(Number::from(0_u8)));
        return;
    }
    if let Some(count) = retries {
        fields.insert("max_retries".to_owned(), count);
    }
}
