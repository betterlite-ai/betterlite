use super::fields::{argument, opt_text, take_map, take_text_map};
use super::{EndpointError, GenericError, Json, RequestMap, convert};
use crate::completion::ports::SessionTimeouts;
use crate::moderation::convert::{SettingsWire, TextArguments, TextCallWire};
use betterlite_context::non_default_params::{
    Params,
    filters::{Endpoint, get_non_default_params, get_standard_openai_params, non_default_kwargs},
    pre_process::{PreProcessOptions, PreProcessRequest, pre_process_non_default_params},
};
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_core::message_utilities::small_helpers::should_run_mock_completion;
use betterlite_models::call_helpers::drop_params::normalize_drop_params;
use betterlite_models::headers::{
    affinity::{AffinityParams, add_provider_affinity_header},
    provider_specific::{ProviderSpecificHeader, provider_specific_headers},
};
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS;
use betterlite_sdk::completion_request::{
    call::PreparedTimeout,
    ports::{CompletionTimeout as _, TimeoutRequest},
};
use serde_json::Number;

// Chat fallbacks receive the original user message because their request builder
// also sees litellm_system_prompt and applies its own system-message mapping.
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

pub(in crate::router_call::endpoints) fn prepare(
    mut args: RequestMap,
) -> Result<TextCallWire, GenericError> {
    let timeout = args.shift_remove("timeout");
    let mut arguments: TextArguments = convert(&args)?;
    let model = arguments.model.as_deref().unwrap_or_default();
    if !model.contains('/') {
        arguments
            .custom_llm_provider
            .get_or_insert_with(|| "openai".to_owned());
    }
    // main.py retags non-chat OpenAI models before completion selects scoped headers.
    let provider = match arguments
        .custom_llm_provider
        .as_deref()
        .or_else(|| model.split_once('/').map(|(prefix, _)| prefix))
    {
        None | Some("openai") => "text-completion-openai",
        Some(other) => other,
    };
    let fields = &mut arguments.extra;
    arguments.timeout = deadline(timeout.as_ref(), fields, provider)?;
    let headers = request_headers(fields, provider)?;
    let option = |key: &str| fields.get(key).unwrap_or(&Json::Null);
    if !should_run_mock_completion(
        option("mock_response"),
        option("mock_tool_calls"),
        option("mock_timeout"),
    ) {
        arguments.provider_body = filter(fields, provider)?;
        if !headers.is_empty() {
            fields.insert("extra_headers".to_owned(), Json::Object(headers));
        }
    }
    Ok(TextCallWire {
        arguments,
        settings: SettingsWire::default(),
    })
}

fn deadline(
    timeout: Option<&Json>,
    fields: &RequestMap,
    provider: &str,
) -> Result<Option<f64>, GenericError> {
    let request = TimeoutRequest {
        model_timeout: timeout,
        timeout: None,
        request_timeout: fields.get("request_timeout"),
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

fn request_headers(fields: &mut RequestMap, provider: &str) -> Result<RequestMap, GenericError> {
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
        let matching = provider_specific_headers(Some(&entries), Some(provider));
        headers.extend(
            matching
                .into_iter()
                .map(|(name, value)| (name, Json::Text(value))),
        );
    }
    fields.insert("extra_headers".to_owned(), Json::Object(headers));
    let merged = take_text_map(fields, "extra_headers")?
        .into_iter()
        .collect();
    let result = if fields.contains_key("provider_affinity_header") {
        let affinity: AffinityParams = convert(fields)?;
        add_provider_affinity_header(&merged, &affinity).map_err(EndpointError::Invalid)?
    } else {
        merged
    };
    Ok(result
        .into_iter()
        .map(|(name, value)| (name, Json::Text(value)))
        .collect())
}

fn filter(fields: &mut RequestMap, provider: &str) -> Result<RequestMap, GenericError> {
    fields.shift_remove("engine");
    fields.shift_remove("prompt_cache_retention");
    let drops: Vec<String> = fields
        .get("additional_drop_params")
        .map(convert)
        .transpose()?
        .unwrap_or_default();
    set_retries(fields);
    let params: Params = convert(fields)?;
    let standard = get_non_default_params(&get_standard_openai_params(&params));
    let special = non_default_kwargs(&params, Endpoint::Completion);
    let request = PreProcessRequest {
        passed_params: &standard,
        special_params: &special,
        custom_llm_provider: provider,
        additional_drop_params: &drops,
        provider_config: None,
    };
    let options = PreProcessOptions {
        remove_sensitive_keys: false,
        add_provider_specific_params: true,
    };
    let mapped =
        pre_process_non_default_params(&request, options).map_err(EndpointError::Invalid)?;
    let mut filtered = apply_nested_drop_params(mapped, &drops).map_err(EndpointError::Invalid)?;
    let body = filtered.remove("extra_body");
    if normalize_drop_params(fields.get("drop_params")) == Some(true) {
        filtered.retain(|name, _| SUPPORTED_PARAMS.contains(&name.as_str()));
    }
    *fields = convert(&filtered)?;
    Ok(body.as_ref().map(convert).transpose()?.unwrap_or_default())
}

fn set_retries(fields: &mut RequestMap) {
    let routed = ["metadata", "litellm_metadata"].into_iter().any(|name| {
        matches!(fields.get(name), Some(Json::Object(data)) if data.contains_key("model_group"))
    });
    let retries = fields.shift_remove("num_retries");
    if routed {
        fields.insert("max_retries".to_owned(), Json::Number(Number::from(0_u8)));
    } else if let Some(count) = retries {
        fields.insert("max_retries".to_owned(), count);
    }
}
