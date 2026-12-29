pub(in crate::router_call::endpoints) mod bounds;
use super::error::status;
use super::fields::{argument, opt_text};
use super::{EndpointError, GenericError, Json, RequestMap, convert};
use crate::completion::ports::SessionTimeouts;
use crate::images::error::context;
use crate::moderation::convert::{SettingsWire, TextArguments, TextCallWire};
use crate::moderation::session::TextSession;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_core::message_utilities::small_helpers::should_run_mock_completion;
use betterlite_error::error::ErrorClass;
use betterlite_models::{
    call_helpers::drop_params::{drop_params_env_flag, normalize_drop_params},
    provider_defaults_b::globals::GlobalCredentials,
};
use betterlite_openai::text_completion_execution::request::Parameters;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_sdk::completion_request::{
    call::PreparedTimeout,
    ports::{CompletionTimeout as _, TimeoutRequest},
};
use serde_json::Number;

const MOCK_OPTIONS: [&str; 3] = ["mock_response", "mock_tool_calls", "mock_timeout"];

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
    let preparation = parameters(session, provider, bare, fields, arguments.stream);
    let result = preparation.prepare(convert(fields)?).await;
    arguments.provider_options = result.map_err(|failure| match failure.error_type.as_deref() {
        Some("None") => {
            let details = context(failure.message, None, Some(provider.to_owned()));
            GenericError::from(ErrorClass::UnsupportedParams(Box::new(details)))
        }
        None | Some(_) => status(Some(failure.status), failure.message),
    })?;
    if !arguments.provider_options.contains_key("stream") {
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

fn parameters<'call>(
    session: &'call TextSession,
    provider: &'call str,
    model: &'call str,
    fields: &mut RequestMap,
    streamed: Option<bool>,
) -> Parameters<'call> {
    set_retries(fields);
    if let Some(stream) = streamed {
        fields.insert("stream".to_owned(), Json::Bool(stream));
    }
    let setting = fields.shift_remove("_litellm_drop_params");
    let global_drop_params = normalize_drop_params(setting.as_ref()).unwrap_or_else(|| {
        let global = session.environment.get("LITELLM_DROP_PARAMS");
        drop_params_env_flag(global.map(String::as_str)).enabled
    });
    let source = ChatParams {
        resolution: &session.context(&GlobalCredentials::default()),
        cost_map: &session.model_cost.load().cost_map,
    };
    let supported = source.supported(model, Some(provider), None);
    Parameters {
        provider,
        model,
        global_drop_params,
        supported: supported.unwrap_or_default(),
        capabilities: &session.catalog,
        catalog: &session.capabilities,
        defaults: DeploymentDropPolicy::default(),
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
