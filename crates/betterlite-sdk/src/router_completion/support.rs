use std::mem::take;

use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use super::ports::{ApiBaseLookup, CompletionTimeouts};
use super::types::{AttemptScope, Deployment, DeploymentSlot, RouterError};
use super::{ATTEMPTED_TARGETS, CONTENT_BLOCKED, RouterCompletion, SILENT_MODEL};
use crate::call_setup::RequestMap;

// One attempt's state: the request copy taken before selection, the pick and the group it serves.
pub(crate) struct AttemptContext {
    pub(crate) group: String,
    pub(crate) messages: Json,
    pub(crate) stream_request: RequestMap,
    pub(crate) deployment: Deployment,
    pub(crate) request: RequestMap,
    pub(crate) model_name: Option<String>,
    pub(crate) scope: AttemptScope,
}

#[derive(Clone, Copy)]
pub(crate) enum ClientKind {
    Sync,
    Async,
}

pub(crate) fn prepare_call(request: &mut RequestMap, attempt: &str) -> Result<String, RouterError> {
    let model = text_field(request, "model")?.to_owned();
    request.insert(String::from("messages"), Json::List(message_list(request)?));
    request.insert(
        String::from(super::ORIGINAL_FUNCTION),
        Json::Text(String::from(attempt)),
    );
    Ok(model)
}

// _update_kwargs_with_deployment and input_kwargs in LiteLLM's order, with the client its path picks.
pub(crate) fn finish_arguments(
    router: &RouterCompletion,
    params: &mut JsonObject,
    context: &mut AttemptContext,
    kind: ClientKind,
) -> Result<RequestMap, RouterError> {
    context
        .request
        .entry(String::from("messages"))
        .or_insert_with(|| context.messages.clone());
    let clients = router.parts.clients.as_ref();
    let settings = &router.settings;
    clients.update(&context.deployment, &mut context.request)?;
    let group = context.request.shift_remove_entry("model");
    if let Some(timeout) = resolve_timeout(router, context)? {
        context.request.insert(String::from("timeout"), timeout);
    }
    if !settings.default_litellm_params.is_empty() {
        router.update_kwargs_with_default_litellm_params(&mut context.request, "metadata")?;
    }
    context.request.shift_remove(SILENT_MODEL);
    let potential = match kind {
        ClientKind::Sync => clients.sync_client(&context.deployment, &context.request),
        ClientKind::Async => clients.async_client(&context.deployment, &context.request),
    };
    let client = model_client(potential, &context.request);
    params.insert(String::from("messages"), context.messages.clone());
    params.insert(
        String::from("caching"),
        Json::Bool(settings.cache_responses),
    );
    params.insert(String::from("client"), client);
    params.extend(context.request.clone());
    params.shift_remove(ATTEMPTED_TARGETS);
    context.request.extend(group);
    Ok(take(params))
}

fn resolve_timeout(
    router: &RouterCompletion,
    context: &AttemptContext,
) -> Result<Option<Json>, RouterError> {
    let sources = [&context.request, &context.deployment.litellm_params];
    let streaming = matches!(context.request.get("stream"), Some(Json::Bool(true)));
    let present = |value: &&Json| !matches!(value, Json::Null);
    let streams = sources.map(|source| source.get("stream_timeout"));
    let deadline = streams.into_iter().flatten().find(present);
    if let Some(value) = deadline.filter(|_| streaming) {
        return Ok(Some(value.clone()));
    }
    let timeouts = router.parts.fallbacks.router_timeouts();
    let as_json = |seconds| {
        Number::from_f64(seconds)
            .map(Json::Number)
            .ok_or_else(|| RouterError::from("the router timeout must be finite"))
    };
    let stream = timeouts.stream_timeout.or(timeouts.request_timeout);
    if let Some(seconds) = stream.filter(|_| streaming) {
        return as_json(seconds).map(Some);
    }
    let ordinary = sources
        .into_iter()
        .flat_map(|source| [source.get("timeout"), source.get("request_timeout")]);
    let defaults = &router.settings.default_litellm_params;
    let stream_default = defaults.get("stream_timeout").filter(|_| streaming);
    let mut candidates = stream_default.into_iter().chain(ordinary.flatten());
    let selected = candidates.find(present).cloned();
    // Only the implicit package timeout can be omitted from a plain call.
    if defaults.is_empty()
        && !timeouts.explicit_timeout
        && timeouts.request_timeout.is_none()
        && timeouts.timeout.to_bits() == CompletionTimeouts::PACKAGE_DEFAULT.timeout.to_bits()
        && sources.iter().all(|source| !source.contains_key("timeout"))
    {
        return Ok(selected);
    }
    let seconds = timeouts.request_timeout.unwrap_or(timeouts.timeout);
    selected.map_or_else(|| as_json(seconds), Ok).map(Some)
}

pub(crate) fn text_field<'request>(
    request: &'request RequestMap,
    field: &str,
) -> Result<&'request str, RouterError> {
    if let Some(Json::Text(text)) = request.get(field) {
        return Ok(text);
    }
    Err(RouterError::from(format!(
        "the {field} value must be a string"
    )))
}

pub(crate) fn message_list(request: &RequestMap) -> Result<Vec<Json>, RouterError> {
    if let Some(Json::List(messages)) = request.get("messages") {
        return Ok(messages.clone());
    }
    Err(RouterError::from(
        "the messages value must be a list of messages",
    ))
}

pub(crate) fn stream_flag(request: &RequestMap) -> Result<bool, RouterError> {
    match request.get("stream") {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(flag)) => Ok(*flag),
        Some(_) => Err(RouterError::from("the stream value must be a boolean")),
    }
}

pub(crate) fn optional_text_removed(
    request: &mut RequestMap,
    field: &str,
) -> Result<Option<String>, RouterError> {
    match request.shift_remove(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text)),
        Some(_) => Err(RouterError::from(format!(
            "the {field} value must be a string"
        ))),
    }
}

pub(crate) fn chain(request: &RequestMap, key: &str, configured: &Json) -> Json {
    request
        .get(key)
        .map_or_else(|| configured.clone(), Json::clone)
}

// fallbacks_disabled_for_request: the raw kwarg, or the router-internal key the fallback engine stamps.
pub(crate) fn fallbacks_disabled(request: &RequestMap) -> bool {
    if matches!(request.get("disable_fallbacks"), Some(Json::Bool(true))) {
        return true;
    }
    ["metadata", "litellm_metadata"].into_iter().any(|name| {
        matches!(
            request.get(name),
            Some(Json::Object(bucket))
                if matches!(bucket.get("_disable_fallbacks"), Some(Json::Bool(true)))
        )
    })
}

// CustomStreamWrapper's custom_llm_provider: the deployment's own, else the model's prefix.
pub(crate) fn provider_name(params: &JsonObject, model: &str) -> Option<String> {
    if let Some(Json::Text(provider)) = params.get("custom_llm_provider") {
        return Some(provider.clone());
    }
    model
        .split_once('/')
        .map(|(provider, _)| provider.to_owned())
}

// _get_async_openai_model_client's dynamic key rule: a caller key the cached client doesn't hold builds its own client.
pub(crate) fn model_client(potential: Json, request: &RequestMap) -> Json {
    let dynamic = match request.get("api_key") {
        None | Some(Json::Null) => return potential,
        Some(value) => value,
    };
    let Json::Object(fields) = &potential else {
        return potential;
    };
    if fields.get("api_key").is_some_and(|key| key == dynamic) {
        potential
    } else {
        Json::Null
    }
}

pub(crate) fn content_policy_error(model: &str) -> RouterError {
    let details =
        ResponseDetails::for_provider(String::from(CONTENT_BLOCKED), Some(model.to_owned()), "");
    RouterError::from(ErrorClass::ContentPolicyViolation(Box::new(details)))
}

pub(crate) fn release_slot(slot: Option<Box<dyn DeploymentSlot>>) {
    if let Some(held) = slot {
        held.release();
    }
}

// LiteLLM's error text prints a Python None for a timeout the deployment never set.
pub(crate) fn debug_value(value: Option<&Json>) -> String {
    match value {
        Some(Json::Bool(true)) => String::from("True"),
        Some(Json::Bool(false)) => String::from("False"),
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Number(number)) => number.to_string(),
        Some(structured @ (Json::List(_) | Json::Object(_))) => {
            serde_json::to_string(structured).unwrap_or_default()
        }
        None | Some(Json::Null) => String::from("None"),
    }
}

pub(crate) fn set_hidden_param(body: &mut Json, key: &str, value: Json) {
    let Json::Object(fields) = body else {
        return;
    };
    let hidden = fields
        .entry(String::from("_hidden_params"))
        .or_insert_with(|| Json::Object(JsonObject::new()));
    if let Json::Object(hidden_fields) = hidden {
        hidden_fields.insert(key.to_owned(), value);
    }
}

// CustomStreamWrapper.__init__ seeds model_id, api_base and its own empty additional_headers.
pub(crate) fn initial_hidden_params(
    deployment: &Deployment,
    lookup: &dyn ApiBaseLookup,
) -> JsonObject {
    let mut hidden = JsonObject::new();
    let id = deployment
        .model_info
        .get("id")
        .cloned()
        .unwrap_or(Json::Null);
    let params = &deployment.litellm_params;
    let model = text_field(params, "model").unwrap_or_default();
    let base = lookup
        .api_base(model, params)
        .map_or(Json::Null, Json::Text);
    hidden.insert(String::from("model_id"), id);
    hidden.insert(String::from("api_base"), base);
    hidden.insert(
        String::from("additional_headers"),
        Json::Object(JsonObject::new()),
    );
    hidden
}

pub(super) fn with_identity(body: &mut Json, mut hidden: JsonObject) {
    // The stream seed's empty headers must never replace a provider's response headers.
    hidden.shift_remove("additional_headers");
    for (name, value) in hidden {
        set_hidden_param(body, &name, value);
    }
}

// kwargs.setdefault(name, {}).update(metadata_defaults): the defaults win over the request's own metadata keys.
pub(crate) fn merge_metadata(
    request: &mut RequestMap,
    metadata_key: &str,
    defaults: JsonObject,
) -> Result<(), RouterError> {
    let bucket = request
        .entry(metadata_key.to_owned())
        .or_insert_with(|| Json::Object(JsonObject::new()));
    if matches!(bucket, Json::Null) {
        *bucket = Json::Object(JsonObject::new());
    }
    let Json::Object(fields) = bucket else {
        return Err(RouterError::from(format!(
            "the {metadata_key} value must be an object"
        )));
    };
    fields.extend(defaults);
    Ok(())
}
