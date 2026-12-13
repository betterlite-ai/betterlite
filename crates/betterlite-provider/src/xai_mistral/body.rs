use super::{
    Body, ChatOperation, Deployment, Object, OperationError, chat_request_fields, convert, failed,
};
use betterlite_config::sections::{Section as _, mistral_options as mistral_options_section};
use betterlite_core::xai_mistral::Efforts;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::ParameterMapping;
use betterlite_openai::chat_content::{ChatContent, RefuseDownloads};
use betterlite_openai::mistral_chat::request;
use betterlite_openai::mistral_options;
use betterlite_openai::xai_chat::{params, request as grok};
use betterlite_prompts::arguments::json::Json;
use std::collections::BTreeMap;

use crate::prepared::body::{drop_nested_paths, listed_parameters, parameter_policy};

// request controls betterlite reads itself; they never belong in a provider body
const LOCAL_CONTROLS: [&str; 2] = ["headers", "use_xai_oauth"];

pub(super) fn chat_body(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
) -> Result<Body, OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let messages = &chat.request.messages;
    let xai = deployment.model.starts_with("xai/");
    let supports = deployment.regional.as_deref().is_some_and(|runtime| {
        runtime.supports_reasoning(model, if xai { "xai" } else { "mistral" })
    });
    if xai {
        let supported = params::supported_with(model, supports);
        let (mapped, extras) =
            accepted(listed_parameters(&fields, &supported, model, deployment)?)?;
        let mut optional = Body::new();
        params::map_openai_params(model, supports, &convert(mapped)?, &mut optional)
            .map_err(|error| failed(error.to_string()))?;
        let mut output = grok::transform_request(&ChatContent {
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
        .map_err(|error| failed(error.to_string()))?;
        insert_extras(&mut output, extras)?;
        apply_overrides(&mut output, &fields, deployment)?;
        return Ok(output);
    }
    let supported = mistral_options::supported_openai_params(model, supports);
    let (mapped, extras) = accepted(listed_parameters(&fields, &supported, model, deployment)?)?;
    mistral_body(chat, deployment, model, mapped, extras)
}

// The leaf mappers see the accepted names; the provider's own extras go out at the top level afterwards
fn accepted(mut mapping: ParameterMapping) -> Result<(Object, Object), OperationError> {
    // LiteLLM reads max_tokens before max_completion_tokens, so the latter wins; a BTreeMap orders them the other way
    if let Some(value) = mapping.standard.get("max_completion_tokens").cloned() {
        mapping.standard.insert(String::from("max_tokens"), value);
        mapping.standard.remove("max_completion_tokens");
    }
    let mut mapped = mapping.standard;
    mapped.extend(mapping.provider_fields.clone());
    Ok((convert(mapped)?, convert(mapping.provider_fields)?))
}

fn mistral_body(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    input: Object,
    extras: Object,
) -> Result<Body, OperationError> {
    let messages = &chat.request.messages;
    let mut output = Object::new();
    let selector = Efforts(deployment.anthropic.as_deref().map(|runtime| &runtime.map));
    let ordered = input.into_iter().collect::<Vec<_>>();
    mistral_options::map_openai_params(
        &ordered,
        &mut output,
        model,
        &selector,
        max_recurse_depth(deployment),
    );
    let transformed = request::transform_request(&request::RequestTransform {
        model,
        messages,
        optional_params: &convert(output)?,
        downloads: &RefuseDownloads,
    })
    .map_err(|error| failed(error.to_string()))?;
    let mut body = hoist_extra_body(transformed, extras)?;
    let fields = chat_request_fields(&chat.request)?.params;
    apply_overrides(&mut body, &fields, deployment)?;
    Ok(body)
}

fn apply_overrides(
    body: &mut Body,
    fields: &indexmap::IndexMap<String, JsonValue>,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    let (policy, _) = parameter_policy(fields, deployment)?;
    for name in &policy.allowed_openai_params {
        if let Some(value) = fields.get(name) {
            body.insert(name.clone(), convert(value)?);
        }
    }
    if let Some(JsonValue::Object(extra)) = fields.get("extra_body") {
        for (name, value) in extra {
            body.insert(name.clone(), convert(value)?);
        }
    }
    drop_nested_paths(body, &policy.additional_drop_params)?;
    Ok(())
}

// LiteLLM pops extra_body before the transform and merges it over the body after, top level and winning
fn hoist_extra_body(mut body: Body, extras: Object) -> Result<Body, OperationError> {
    let generated = match body.shift_remove("extra_body") {
        Some(Json::Object(fields)) => fields,
        Some(_) | None => Body::new(),
    };
    insert_extras(&mut body, extras)?;
    for (name, value) in generated {
        body.insert(name, value);
    }
    Ok(body)
}

// both chat families forward the provider's own extras, but the request controls stay with betterlite
fn insert_extras(body: &mut Body, extras: Object) -> Result<(), OperationError> {
    for (name, value) in convert::<_, Body>(extras)? {
        if !LOCAL_CONTROLS.contains(&name.as_str()) {
            body.insert(name, value);
        }
    }
    Ok(())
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
