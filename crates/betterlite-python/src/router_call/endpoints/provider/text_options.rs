pub(in crate::router_call::endpoints) mod bounds;
use super::error::status;
use super::fields::{argument, opt_text, take_map, text_at};
use super::{EndpointError, GenericError, Json, RequestMap, convert};
use crate::completion::ports::SessionTimeouts;
use crate::images::error::context;
use crate::moderation::convert::{SettingsWire, TextArguments, TextCallWire};
use crate::moderation::session::TextSession;
use crate::moderation::text::global_drop;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_context::non_default_params::{
    Params,
    filters::{Endpoint, get_non_default_params, get_standard_openai_params, non_default_kwargs},
    pre_process::{PreProcessOptions, PreProcessRequest, pre_process_non_default_params},
};
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_core::message_utilities::small_helpers::should_run_mock_completion;
use betterlite_error::error::ErrorClass;
use betterlite_models::identity::provider_id::ProviderId::{
    self, FireworksAi, TextCompletionInception, TextCompletionOpenai, TogetherAi,
};
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_execution::failure::PreparationError;
use betterlite_openai::text_completion_execution::http::headers::{ExtraHeaders, ScopedHeaders};
use betterlite_openai::text_completion_execution::request::{
    self, Parameters, prepared::PreparedOptions,
};
use betterlite_openai::text_completion_transport::stream::TEXT_COMPLETION_PROVIDER;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router_ports::completion_ports::clients::TEXT_PRICING;
use betterlite_sdk::completion_request::{
    call::PreparedTimeout,
    ports::{CompletionTimeout as _, TimeoutRequest},
};
use serde_json::Number;

const MOCK_OPTIONS: [&str; 3] = ["mock_response", "mock_tool_calls", "mock_timeout"];

pub(in super::super) fn complete_default(args: &mut RequestMap, defaults: &RequestMap) {
    let name = "complete_response";
    args.retain(|key, value| key != name || *value != Json::Null);
    if let Some(value) = defaults.get(name) {
        args.entry(name.to_owned()).or_insert_with(|| value.clone());
    }
}

// The chat fallback needs the original user message to apply the system prompt once.
pub(super) fn project_prompt(args: &mut RequestMap) -> Result<Option<Vec<Json>>, GenericError> {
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

pub(super) fn target<'model>(
    model: &'model str,
    custom: Option<&'model str>,
    session: &TextSession,
) -> (&'model str, &'model str) {
    let (prefix, suffix) = model.split_once('/').unwrap_or(("openai", model));
    let selected = custom.unwrap_or(prefix);
    let bare = if prefix == selected { suffix } else { model };
    let provider = match selected {
        "openai" if !session.capabilities.chat_models.contains(bare) => TEXT_COMPLETION_PROVIDER,
        other => other,
    };
    (provider, bare)
}

pub(super) fn stream_billing(
    args: &mut RequestMap,
) -> Result<Option<(RequestMap, RequestMap)>, GenericError> {
    let Some(prices) = take_map(args, TEXT_PRICING)? else {
        return Ok(None);
    };
    // Pricing reads the deployment's drop and allow lists before request preparation.
    bounds::check_text_options(args)?;
    let drops = names(args, "additional_drop_params")?;
    if drops.iter().any(|key| key == "stream") {
        return Ok(None);
    }
    let mut options = RequestMap::new();
    if !drops.iter().any(|key| key == "service_tier")
        && let Some(tier) = text_at(args, "service_tier")?
    {
        options.insert("service_tier".to_owned(), Json::Text(tier));
    }
    Ok(Some((prices, options)))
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
    let (provider, bare) = target(model, custom.as_deref(), session);
    let fields = &mut arguments.extra;
    arguments.timeout = deadline(requested.as_ref(), fields, provider)?;
    let global = global_drop(session, arguments.global_drop_params.as_ref());
    set_retries(fields);
    if let Some(stream) = arguments.stream {
        fields.insert("stream".to_owned(), Json::Bool(stream));
    }
    let headers = (&arguments.scoped_headers, arguments.extra_headers.as_ref());
    arguments.provider_options = filter(fields, (provider, bare), session, global, headers).await?;
    if !arguments.provider_options.params.contains_key("stream") {
        arguments.stream = None;
    }
    let mut filtered = RequestMap::new();
    let [response, tools, timeout] = MOCK_OPTIONS.map(|key| fields.get(key).unwrap_or(&Json::Null));
    if should_run_mock_completion(response, tools, timeout) {
        filtered.extend(fields.extract_if(.., |key, _| MOCK_OPTIONS.contains(&key.as_str())));
    }
    arguments.extra = filtered;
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

async fn filter(
    fields: &RequestMap,
    (provider, model): (&str, &str),
    session: &TextSession,
    global: bool,
    (scoped, extra): (&ScopedHeaders, Option<&ExtraHeaders>),
) -> Result<PreparedOptions, GenericError> {
    let params = convert(fields)?;
    let result = if let Ok(
        id @ (FireworksAi | TogetherAi | TextCompletionOpenai | TextCompletionInception),
    ) = provider.parse()
    {
        let preparation = parameters(session, id, model, fields, global);
        request::prepare(preparation, params, (scoped, extra)).await
    } else {
        // Routed OpenAI streams stay on this deployment. Other chat calls hand off the original arguments.
        let prepared = scoped.prepare(extra, &params, provider);
        let options = if provider == "openai" && fields.get("stream") == Some(&Json::Bool(true)) {
            chat_options(params, &names(fields, "additional_drop_params")?)?
        } else {
            Object::new()
        };
        prepared
            .map(|headers| PreparedOptions {
                params: options,
                headers,
            })
            .map_err(PreparationError::Request)
    };
    result.map_err(|failure| match failure {
        PreparationError::Unsupported(_) | PreparationError::Together(_) => {
            let message = failure.to_string();
            let details = context(message, Some(model.to_owned()), Some(provider.to_owned()));
            GenericError::from(ErrorClass::UnsupportedParams(Box::new(details)))
        }
        PreparationError::Request(error) => status(Some(error.status), error.message),
    })
}

fn chat_options(mut params: Params, paths: &[String]) -> Result<Object, GenericError> {
    params.remove("engine");
    let request = PreProcessRequest {
        passed_params: &get_non_default_params(&get_standard_openai_params(&params)),
        special_params: &non_default_kwargs(&params, Endpoint::Completion),
        custom_llm_provider: "openai",
        additional_drop_params: paths,
        provider_config: None,
    };
    let options = PreProcessOptions {
        remove_sensitive_keys: false,
        add_provider_specific_params: true,
    };
    let input =
        pre_process_non_default_params(&request, options).map_err(EndpointError::Invalid)?;
    let filtered = apply_nested_drop_params(input, paths).map_err(EndpointError::Invalid)?;
    convert(&filtered)
}

fn parameters<'call>(
    session: &'call TextSession,
    provider: ProviderId,
    model: &'call str,
    fields: &'call RequestMap,
    global_drop_params: bool,
) -> Parameters<'call> {
    let source = ChatParams {
        resolution: &session.context(&GlobalCredentials::default()),
        cost_map: &session.model_cost.load().cost_map,
    };
    let base = text(fields, "base_model").or_else(|| match fields.get("model_info") {
        Some(Json::Object(data)) => text(data, "base_model"),
        Some(_) | None => None,
    });
    let supported = source.supported(model, Some(<&str>::from(provider)), base);
    Parameters {
        provider,
        base_model: base,
        model,
        global_drop_params,
        supported: supported.unwrap_or_default(),
        capabilities: &session.catalog,
        catalog: &session.capabilities,
        defaults: DeploymentDropPolicy::default(),
    }
}

pub(super) fn names(fields: &RequestMap, key: &str) -> Result<Vec<String>, GenericError> {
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
