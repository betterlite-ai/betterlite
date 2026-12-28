pub(in crate::router_call::endpoints) mod bounds;

use self::bounds::check_text_options;
use super::fields::{argument, opt_text, take_map, take_text_map};
use super::{EndpointError, GenericError, Json, RequestMap, convert};
use crate::completion::ports::SessionTimeouts;
use crate::images::error::context;
use crate::moderation::convert::{SettingsWire, TextArguments, TextCallWire};
use betterlite_context::non_default_params::{
    Params,
    filters::{Endpoint, get_non_default_params, get_standard_openai_params, non_default_kwargs},
    pre_process::{PreProcessOptions, PreProcessRequest, pre_process_non_default_params},
};
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_core::message_utilities::small_helpers::should_run_mock_completion;
use betterlite_error::error::ErrorClass;
use betterlite_models::call_helpers::drop_params::normalize_drop_params;
use betterlite_models::headers::{
    affinity::{AffinityParams, add_provider_affinity_header},
    provider_specific::{ProviderSpecificHeader, provider_specific_headers},
};
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS;
use betterlite_openai::{
    agent_and_diffusion_hosts::inception_fim::SUPPORTED_PARAMS as INCEPTION_PARAMS,
    fireworks_ai_text_completion::supported::SUPPORTED_OPENAI_PARAMS as FIREWORKS_PARAMS,
};
use betterlite_sdk::completion_request::{
    call::PreparedTimeout,
    ports::{CompletionTimeout as _, TimeoutRequest},
};
use serde_json::Number;
use std::collections::BTreeSet;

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

pub(in crate::router_call::endpoints) fn prepare(
    mut args: RequestMap,
    chat_models: &BTreeSet<String>,
) -> Result<TextCallWire, GenericError> {
    check_text_options(&args)?;
    let timeout = args.shift_remove("timeout");
    let mut arguments: TextArguments = convert(&args)?;
    let model = arguments.model.as_deref().unwrap_or_default();
    let provider = selected_provider(model, &mut arguments.custom_llm_provider);
    let fields = &mut arguments.extra;
    arguments.timeout = deadline(timeout.as_ref(), fields, provider)?;
    let supported = supported_options(model, provider, chat_models);
    let (mut filtered, body) = filter(fields, provider, supported, &mut arguments.stream)?;
    let headers = request_headers(fields, provider)?;
    carry_mocks(fields, &mut filtered);
    if !headers.is_empty() {
        filtered.insert("extra_headers".to_owned(), Json::Object(headers));
    }
    arguments.extra = filtered;
    arguments.provider_body = body;
    Ok(TextCallWire {
        arguments,
        settings: SettingsWire::default(),
    })
}

// main.py retags OpenAI text models before selecting scoped headers.
fn selected_provider<'request>(
    model: &'request str,
    configured: &'request mut Option<String>,
) -> &'request str {
    if !model.contains('/') {
        configured.get_or_insert_with(|| "openai".to_owned());
    }
    match configured
        .as_deref()
        .or_else(|| model.split_once('/').map(|(prefix, _)| prefix))
    {
        None | Some("openai") => "text-completion-openai",
        Some(other) => other,
    }
}

fn supported_options(
    model: &str,
    provider: &str,
    chat_models: &BTreeSet<String>,
) -> Option<&'static [&'static str]> {
    let model_name = model.split_once('/').map_or(model, |(_, bare)| bare);
    match provider {
        "text-completion-openai" if !chat_models.contains(model_name) => Some(&SUPPORTED_PARAMS),
        "fireworks_ai" => Some(&FIREWORKS_PARAMS),
        "text-completion-inception" => Some(INCEPTION_PARAMS),
        "together_ai" => Some(&SUPPORTED_PARAMS),
        _ => None,
    }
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
    affinity_headers(fields)
}

fn affinity_headers(fields: &mut RequestMap) -> Result<RequestMap, GenericError> {
    let merged = take_text_map(fields, "extra_headers")?;
    if !fields.contains_key("provider_affinity_header") {
        return Ok(wire_headers(merged));
    }
    let affinity: AffinityParams = convert(fields)?;
    let combined = add_provider_affinity_header(&merged.into_iter().collect(), &affinity)
        .map_err(EndpointError::Invalid)?;
    fields.insert(
        "extra_headers".to_owned(),
        Json::Object(wire_headers(combined)),
    );
    take_text_map(fields, "extra_headers").map(wire_headers)
}

fn wire_headers<Headers>(headers: Headers) -> RequestMap
where
    Headers: IntoIterator<Item = (String, String)>,
{
    headers
        .into_iter()
        .map(|(name, value)| (name, Json::Text(value)))
        .collect()
}

fn filter(
    fields: &mut RequestMap,
    provider: &str,
    supported: Option<&[&str]>,
    stream: &mut Option<bool>,
) -> Result<(RequestMap, RequestMap), GenericError> {
    fields.shift_remove("engine");
    fields.shift_remove("prompt_cache_retention");
    let paths = drop_paths(fields)?;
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
    let mapped =
        pre_process_non_default_params(&request, options).map_err(EndpointError::Invalid)?;
    let mut filtered = apply_nested_drop_params(mapped, &paths).map_err(EndpointError::Invalid)?;
    let body = filtered.remove("extra_body");
    let drop = normalize_drop_params(fields.get("drop_params")) == Some(true);
    provider_options(&mut filtered, provider, supported, drop)?;
    Ok((
        convert(&filtered)?,
        body.as_ref().map(convert).transpose()?.unwrap_or_default(),
    ))
}

fn drop_paths(fields: &RequestMap) -> Result<Vec<String>, GenericError> {
    Ok(fields
        .get("additional_drop_params")
        .filter(|value| !matches!(value, Json::Null))
        .map(convert)
        .transpose()?
        .unwrap_or_default())
}

fn provider_options(
    fields: &mut Params,
    provider: &str,
    supported: Option<&[&str]>,
    drop: bool,
) -> Result<(), GenericError> {
    let Some(supported) = supported else {
        return Ok(());
    };
    if matches!(provider, "fireworks_ai" | "text-completion-inception")
        && let Some(limit) = fields.remove("max_completion_tokens")
    {
        fields.insert("max_tokens".to_owned(), limit);
    }
    let accepts = |name: &str| {
        supported.contains(&name) || matches!(name, "max_retries" | "best_of" | "echo" | "suffix")
    };
    if drop {
        fields.retain(|name, _| accepts(name));
    } else if let Some(name) = fields.keys().find(|name| !accepts(name)) {
        return Err(GenericError::from(ErrorClass::UnsupportedParams(Box::new(
            context(
                format!("betterlite does not support the {name} text completion parameter"),
                None,
                Some(provider.to_owned()),
            ),
        ))));
    }
    Ok(())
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
