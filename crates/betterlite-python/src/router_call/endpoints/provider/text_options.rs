pub(in crate::router_call::endpoints) mod bounds;
mod mapping;
use super::fields::{argument, header_values, opt_text, take_map};
use super::{EndpointError, GenericError, Json, RequestMap, convert};
use crate::completion::ports::SessionTimeouts;
use crate::moderation::convert::{SettingsWire, TextArguments, TextCallWire, chat_messages};
use crate::moderation::session::{DeploymentFacts, TextSession, declared, secret_text};
use crate::moderation::text::{self, TextAnswer};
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
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_openai::agent_and_diffusion_hosts::inception_fim::SUPPORTED_PARAMS as FIM;
use betterlite_openai::fireworks_ai_text_completion::extra_body::map_extra_body_params;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS;
use betterlite_openai::text_completion_transport::call::TextCompletionRequest;
use betterlite_prompts::message_content::Message;
use betterlite_prompts::message_fields::system_prompt::add_system_prompt_to_messages;
use betterlite_sdk::completion_request::{
    call::PreparedTimeout,
    ports::{CompletionTimeout as _, TimeoutRequest},
};
use serde_json::Number;

const MOCK_OPTIONS: [&str; 3] = ["mock_response", "mock_tool_calls", "mock_timeout"];

pub(super) async fn routed(
    mut args: RequestMap,
    session: &TextSession,
    chat: bool,
) -> Result<(TextAnswer, Option<Vec<Json>>), GenericError> {
    let system = if chat && args.get("supports_system_message") != Some(&Json::Bool(false)) {
        opt_text(&mut args, "litellm_system_prompt")?.unwrap_or_default()
    } else {
        String::new()
    };
    let original = project_prompt(&mut args)?;
    let arguments = prepare(args, session).await?.arguments;
    let globals = GlobalCredentials::default();
    let answer = if chat && arguments.extra.is_empty() {
        chat_pending(session, arguments, &system, &globals)?
    } else {
        text::prepare(session, arguments, &globals, None, true)
            .await
            .map_err(|error| GenericError::from(*error.0))?
    };
    Ok((answer, original))
}

fn chat_pending(
    session: &TextSession,
    arguments: TextArguments,
    system: &str,
    globals: &GlobalCredentials,
) -> Result<TextAnswer, GenericError> {
    let model = arguments.model.as_deref().unwrap_or_default();
    let api_key = secret_text(arguments.api_key.as_ref());
    let resolved = session
        .resolve(model, &arguments, api_key.as_ref(), globals)
        .map_err(|error| GenericError::from(*error.0))?;
    let facts = DeploymentFacts {
        resolved: &resolved,
        arguments: &arguments,
        model,
        provider: "openai",
        api_key,
        globals,
    };
    let deployment = session
        .resolved(&declared(&facts), model, "openai", globals)
        .map_err(|error| GenericError::from(*error.0))?;
    let messages = chat_messages(&arguments, false, "openai")
        .map_err(|_error| argument("prompt", "a text prompt"))?;
    let original: Vec<Message> = convert(&messages)?;
    let projected = add_system_prompt_to_messages(&original, system, true);
    let mut optional_params = arguments.provider_options;
    optional_params.insert("stream".to_owned(), convert(&true)?);
    let request = TextCompletionRequest {
        model: arguments.model,
        messages: Some(convert(&projected)?),
        api_key: deployment.api_key.clone(),
        api_base: Some(deployment.api_base.clone()),
        timeout: deployment.timeout_seconds,
        organization: deployment.organization.clone(),
        optional_params,
        headers: None,
        acompletion: true,
    };
    Ok(TextAnswer::Pending(Box::new((deployment, request))))
}

// The chat fallback needs the original user message to apply the system prompt once.
fn project_prompt(args: &mut RequestMap) -> Result<Option<Vec<Json>>, GenericError> {
    let instruction = opt_text(args, "litellm_system_prompt")?.filter(|prompt| !prompt.is_empty());
    let supports_system = match args.shift_remove("supports_system_message") {
        None | Some(Json::Null) => true,
        Some(Json::Bool(supports)) => supports,
        Some(_) => return Err(argument("supports_system_message", "a boolean")),
    };
    let (Some(system), Some(Json::Text(prompt))) = (instruction, args.get("prompt")) else {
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
    let requested = args.shift_remove("timeout");
    let mut arguments: TextArguments = convert(&args)?;
    let model = arguments.model.as_deref().unwrap_or_default();
    let custom = &mut arguments.custom_llm_provider;
    if !model.contains('/') {
        custom.get_or_insert_with(|| "openai".to_owned());
    }
    let (prefix, suffix) = model.split_once('/').unwrap_or(("openai", model));
    let selected = custom.as_deref().unwrap_or(prefix);
    let bare = if prefix == selected { suffix } else { model };
    let provider = match selected {
        "openai" if !session.capabilities.chat_models.contains(bare) => "text-completion-openai",
        other => other,
    };
    let fields = &mut arguments.extra;
    arguments.timeout = deadline(requested.as_ref(), fields, provider)?;
    let (mut filtered, mut options) =
        filter(fields, provider, bare, session, &mut arguments.stream).await?;
    let headers = request_headers(fields, provider)?;
    let [response, tools, timeout] = MOCK_OPTIONS.map(|key| fields.get(key).unwrap_or(&Json::Null));
    if should_run_mock_completion(response, tools, timeout) {
        filtered.extend(fields.extract_if(.., |key, _| MOCK_OPTIONS.contains(&key.as_str())));
    }
    if provider != "text-completion-inception" && !headers.is_empty() {
        options.insert("extra_headers".to_owned(), convert(&headers)?);
    }
    arguments.extra = filtered;
    arguments.provider_options = options;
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
    let entries: Vec<ProviderSpecificHeader> = match fields.get("provider_specific_header") {
        None | Some(Json::Null) => Vec::new(),
        Some(single @ Json::Object(_)) => vec![convert(single)?],
        Some(list) => convert(list)?,
    };
    for (name, value) in provider_specific_headers(Some(&entries), Some(provider)) {
        headers.insert(name, Json::Text(value));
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
    if provider != "openai" {
        fields.shift_remove("prompt_cache_retention");
    }
    let paths = names(fields, "additional_drop_params")?;
    if paths.iter().any(|name| name == "stream") {
        *stream = None;
    }
    set_retries(fields);
    let (input, mut rest) = {
        let mut params: Params = convert(fields)?;
        params.remove("extra_headers");
        let request = PreProcessRequest {
            passed_params: &get_non_default_params(&get_standard_openai_params(&params)),
            special_params: &non_default_kwargs(&params, Endpoint::Completion),
            custom_llm_provider: provider,
            additional_drop_params: &paths,
            provider_config: None,
        };
        let process = |add_provider_specific_params| {
            let options = PreProcessOptions {
                remove_sensitive_keys: false,
                add_provider_specific_params,
            };
            pre_process_non_default_params(&request, options).map_err(EndpointError::Invalid)
        };
        (process(false)?, process(true)?)
    };
    rest.retain(|key, _| !input.contains_key(key));
    rest.extend(mapping::map(input, fields, provider, model, session).await?);
    let filtered = apply_nested_drop_params(rest, &paths).map_err(EndpointError::Invalid)?;
    split_options(filtered, provider, model, session).await
}

async fn split_options(
    mut filtered: Params,
    provider: &str,
    model: &str,
    session: &TextSession,
) -> Result<(RequestMap, Object), GenericError> {
    let typed: &[&str] = match provider {
        "openai" => &[],
        "text-completion-inception" => FIM,
        _ => &SUPPORTED_PARAMS,
    };
    let fireworks = provider == "fireworks_ai";
    let options: Params = filtered
        .extract_if(.., |key, _| match key.as_str() {
            "stream_options" | "response_format" if fireworks => true,
            name => !typed.contains(&name),
        })
        .collect();
    let mut passthrough: Object = convert(&options)?;
    passthrough.retain(|name, value| {
        name != "extra_body" || value.as_object().is_none_or(|body| !body.is_empty())
    });
    if fireworks {
        passthrough =
            map_extra_body_params(&mut session.catalog.as_ref(), model, &passthrough).await;
    }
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
    let selected = routed.then(|| Json::Number(Number::from(0_u8))).or(retries);
    if let Some(count) = selected {
        fields.insert("max_retries".to_owned(), count);
    }
}
