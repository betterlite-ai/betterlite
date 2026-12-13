use super::{
    Body, ChatOperation, Deployment, Object, OperationError, chat_request_fields, convert, failed,
};
use betterlite_config::sections::{Section as _, mistral_options as mistral_options_section};
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::extra_body::{
    ProviderSpecificRequest, add_provider_specific_params,
};
use betterlite_context::non_default_params::filters::{
    Endpoint, apply_openai_param_overrides, non_default_kwargs,
};
use betterlite_context::non_default_params::names::DEFAULT_CHAT_COMPLETION_PARAMS;
use betterlite_core::xai_mistral::Efforts;
use betterlite_models::params::ParameterMapping;
use betterlite_openai::chat_content::{ChatContent, RefuseDownloads};
use betterlite_openai::mistral_chat::request;
use betterlite_openai::mistral_options;
use betterlite_openai::xai_chat::{params, request as grok};
use betterlite_prompts::arguments::json::Json;
use std::collections::BTreeMap;

use crate::prepared::body::{drop_nested_paths, listed_parameters, parameter_policy};
use crate::provider::subscription::provider_error;

// get_optional_params at the pin: the caller's names are validated and mapped, the provider's own names are added
// under extra_body (or top level for Mistral), the allowed names restored, and the nested drop paths applied last.
pub(super) fn optional_params(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    extra_allowed: &[&'static str],
) -> Result<Body, OperationError> {
    let xai = deployment.model.starts_with("xai/");
    let fields = chat_request_fields(&chat.request)?.params;
    let (policy, _call_drop) = parameter_policy(&fields, deployment)?;
    let supports = deployment.regional.as_deref().is_some_and(|runtime| {
        runtime.supports_reasoning(model, if xai { "xai" } else { "mistral" })
    });
    let mut supported = supported_names(deployment, model, supports);
    supported.extend(extra_allowed.iter().copied());
    let mapping = listed_parameters(&fields, &supported, model, deployment)?;
    // _apply_openai_param_overrides reads the values as the caller sent them, before the provider map renames a name
    let mut non_default: Params = convert(mapping.standard.clone())?;
    let optional = map_params(mapping, model, supports, deployment)?;
    // get_non_default_completion_params: the OpenAI names and LiteLLM's own stay out of the provider extras
    let passed = non_default_kwargs(&convert(&fields)?, Endpoint::Completion);
    let drops = flat_drops(&policy.additional_drop_params);
    // the names add_provider_specific_params_to_optional_params counts as OpenAI's own; anything else is an extra
    let openai_params: Vec<&str> = DEFAULT_CHAT_COMPLETION_PARAMS.split_whitespace().collect();
    let request = ProviderSpecificRequest {
        passed_params: &passed,
        // LiteLLM's compatible-provider list holds codestral as well as xai, so the slug decides the branch
        custom_llm_provider: deployment
            .model
            .split_once('/')
            .map_or("mistral", |(slug, _model)| slug),
        openai_params: &openai_params,
        additional_drop_params: &drops,
    };
    let with_params = add_provider_specific_params(optional, &request)
        .map_err(|error| provider_error(error.status_code(), &error))?;
    let mut allowed = policy.allowed_openai_params.clone();
    allowed.extend(extra_allowed.iter().map(|name| (*name).to_owned()));
    let overridden = apply_openai_param_overrides(with_params, &mut non_default, &allowed);
    let mut body: Body = convert(overridden)?;
    // the drop paths run while extra_body is still nested, exactly where LiteLLM deletes them
    drop_nested_paths(&mut body, &policy.additional_drop_params)?;
    Ok(body)
}

fn supported_names(deployment: &Deployment, model: &str, supports: bool) -> Vec<&'static str> {
    if deployment.model.starts_with("xai/") {
        params::supported_with(model, supports)
    } else {
        mistral_options::supported_openai_params(model, supports)
    }
}

// the provider's own map_openai_params over the names that survived validation
fn map_params(
    mapping: ParameterMapping,
    model: &str,
    supports: bool,
    deployment: &Deployment,
) -> Result<Params, OperationError> {
    let mut standard = mapping.standard;
    // LiteLLM reads max_tokens before max_completion_tokens, so the latter wins; a BTreeMap orders them the other way
    if let Some(value) = standard.get("max_completion_tokens").cloned() {
        standard.insert(String::from("max_tokens"), value);
        standard.remove("max_completion_tokens");
    }
    if deployment.model.starts_with("xai/") {
        let mut optional = Body::new();
        params::map_openai_params(model, supports, &convert(standard)?, &mut optional)
            .map_err(|error| failed(error.to_string()))?;
        return convert(optional);
    }
    let ordered = standard.into_iter().collect::<Vec<_>>();
    let selector = Efforts(deployment.anthropic.as_deref().map(|runtime| &runtime.map));
    let mut optional = Object::new();
    mistral_options::map_openai_params(
        &ordered,
        &mut optional,
        model,
        &selector,
        max_recurse_depth(deployment),
    );
    convert(optional)
}

// a name shaped like a nested path is a path, so only the flat names reach the provider-extra filters
fn flat_drops(drops: &[String]) -> Vec<String> {
    drops
        .iter()
        .filter(|name| !name.contains('.') && !name.contains('['))
        .cloned()
        .collect()
}

pub(super) fn chat_body(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
) -> Result<Body, OperationError> {
    let optional = optional_params(chat, deployment, model, &[])?;
    let messages = &chat.request.messages;
    let mut body = if deployment.model.starts_with("xai/") {
        grok::transform_request(&ChatContent {
            model,
            messages,
            optional_params: &optional,
            provider: Some("xai"),
            api_base: Some(&deployment.api_base),
            global_api_base: None,
            openai_system_messages_first: false,
            environment: &BTreeMap::new(),
            downloads: &RefuseDownloads,
        })
        .map_err(|error| failed(error.to_string()))?
    } else {
        request::transform_request(&request::RequestTransform {
            model,
            messages,
            optional_params: &optional,
            downloads: &RefuseDownloads,
        })
        .map_err(|error| failed(error.to_string()))?
    };
    hoist_extra_body(&mut body);
    Ok(body)
}

// LiteLLM sends extra_body's entries at the top level after the transform, and they win over a mapped name
fn hoist_extra_body(body: &mut Body) {
    match body.shift_remove("extra_body") {
        Some(Json::Object(extra)) => body.extend(extra),
        Some(other) => {
            body.insert(String::from("extra_body"), other);
        }
        None => {}
    }
}

fn max_recurse_depth(deployment: &Deployment) -> i64 {
    let empty = BTreeMap::new();
    let environment = deployment
        .self_hosted
        .as_deref()
        .map_or(&empty, |state| &state.environment);
    mistral_options_section::Raw::default()
        .convert(environment)
        .map_or_else(
            |_error| mistral_options_section::Settings::default().max_recurse_depth,
            |settings| settings.max_recurse_depth,
        )
}
