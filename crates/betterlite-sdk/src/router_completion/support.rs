use std::mem::take;

use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::acompletion::apply_stream_deadline;
use super::ports::ApiBaseLookup;
use super::types::{AttemptScope, Deployment, DeploymentSlot, RouterError};
use super::{ATTEMPTED_TARGETS, CONTENT_BLOCKED, RouterCompletion, SILENT_MODEL};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};

const ROUTER_CONTROLS: &str = "timeout request_timeout stream_timeout num_retries retry_after \
    retry_policy model_group_retry_policy default_fallbacks context_window_fallbacks \
    content_policy_fallbacks max_fallbacks disable_fallbacks include_fallback_errors priority \
    specific_deployment client shared_session logger_fn litellm_logging_obj acompletion silent_model";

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
    let clients = router.parts.clients.as_ref();
    context
        .request
        .entry(String::from("messages"))
        .or_insert_with(|| context.messages.clone());
    let requested_choice = context.request.contains_key("tool_choice");
    clients.update(&context.deployment, &mut context.request)?;
    if !requested_choice && context.request.get("tool_choice") == Some(&Json::Null) {
        context.request.shift_remove("tool_choice");
    }
    context.request.shift_remove(SILENT_MODEL);
    let mut kwargs = context.request.clone();
    if !router.settings.default_litellm_params.is_empty() {
        router.update_kwargs_with_default_litellm_params(&mut kwargs, "metadata")?;
        // The provider can retry independently, so router controls must not become its defaults.
        kwargs.retain(|name, _| {
            context.request.contains_key(name)
                || !ROUTER_CONTROLS
                    .split_ascii_whitespace()
                    .any(|key| key == name.as_str())
        });
    }
    apply_stream_deadline(router, context, &mut kwargs);
    let potential = match kind {
        ClientKind::Sync => clients.sync_client(&context.deployment, &kwargs),
        ClientKind::Async => clients.async_client(&context.deployment, &kwargs),
    };
    let client = model_client(potential, &kwargs);
    params.insert(String::from("messages"), context.messages.clone());
    params.insert(
        String::from("caching"),
        Json::Bool(router.settings.cache_responses),
    );
    params.insert(String::from("client"), client);
    params.extend(kwargs);
    params.shift_remove(ATTEMPTED_TARGETS);
    // the request's model is the group name; LiteLLM's kwargs never bind it, so the deployment's stays
    let model_name = context.model_name.clone().unwrap_or_default();
    params.insert(String::from("model"), Json::Text(model_name));
    Ok(take(params))
}

pub(super) fn mock_reply(
    model: &str,
    stream: bool,
    mut body: JsonObject,
    mut chunks: [JsonObject; 2],
) -> CallOutcome {
    if stream {
        for chunk in &mut chunks {
            chunk.insert(String::from("model"), Json::Text(model.to_owned()));
        }
        return CallOutcome::ChatStream(ChatStream {
            model_response: Json::List(chunks.into_iter().map(Json::Object).collect()),
            json_mode: false,
            converted_from_mock: true,
            additional_headers: AdditionalHeaders::new(),
        });
    }
    body.insert(String::from("model"), Json::Text(model.to_owned()));
    CallOutcome::Response(Json::Object(body))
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
    for (name, value) in defaults {
        fields.insert(name, value);
    }
    Ok(())
}
