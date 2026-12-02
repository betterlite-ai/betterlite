use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    MessagesNativeCallResult, MessagesNativeRequest,
};
use betterlite_core::api::messages_native_call::seams::{McpExpansion, MessagesNativeCallSeams};
use betterlite_core::api::messages_native_execute::dispatch::{
    MessagesDispatchOutcome, MessagesDispatchRequest,
};
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryRequest, MessagesEntryResult,
};
use betterlite_core::api::messages_native_execute::pipeline::{self, MessagesEntryOutcome};
use betterlite_core::api::messages_native_execute::seams::{
    MessagesEntrySeams, MessagesInterceptor,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::policies::{GatewayBridge, GatewayMcp, GatewayMetadata};
use super::port::GatewayNativePort;
use super::{GatewayMessagesConfig, GatewayParts, bridge, render};
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::{CallFailure, MessagesCallError};

// litellm.anthropic_messages(**data) composed from the dispatch pipeline down to the rendered answer.
pub(super) async fn dispatch(
    parts: &GatewayParts,
    interceptors: &[Arc<dyn MessagesInterceptor>],
    data: JsonMap,
) -> Result<MessagesOutcome, MessagesCallError> {
    dispatch_with(parts, interceptors, &GatewayMcp, data).await
}

// The same run with the MCP expansion injected, so a test can reach the arm B988 will serve.
pub(super) async fn dispatch_with(
    parts: &GatewayParts,
    interceptors: &[Arc<dyn MessagesInterceptor>],
    mcp: &(dyn McpExpansion + Send + Sync),
    data: JsonMap,
) -> Result<MessagesOutcome, MessagesCallError> {
    let model = text_field(&data, "model").unwrap_or_default();
    let provider = text_field(&data, "custom_llm_provider");
    let redactor = parts
        .redactor
        .as_ref()
        .map_err(|message| render::plain(message.clone()))?;
    let host = parts
        .host
        .as_ref()
        .map_err(|message| render::plain(message.clone()))?;
    let context = FailureContext {
        model: &model,
        provider: provider.as_deref(),
        redactor,
    };
    let errors = render::StreamErrors {
        model: model.clone(),
        provider: provider.clone(),
        redactor: Arc::clone(redactor),
    };
    let request = entry_request(data, parts.settings.default_max_tokens)?;
    let seams = MessagesEntrySeams {
        cache: &parts.cache,
        provider_resolution: &host.anthropic,
        pre_request_hooks: &[],
        search_short_circuits: &[],
        interceptors,
        redactor: Arc::clone(redactor),
    };
    let outcome = pipeline::execute(request, &seams)
        .await
        .map_err(|error| render::failure(context.execute(&error)))?;
    let continuation = match outcome {
        MessagesEntryOutcome::Returned(result) => return render::entry(result, errors),
        MessagesEntryOutcome::Dispatch(continuation) => continuation,
    };
    let input = dispatch_input(&continuation.dispatch, parts)?;
    let port = GatewayNativePort {
        host: parts.host.clone(),
    };
    let catalogs = CatalogSources {
        patterns: &host.anthropic.patterns,
        runtime: &host.anthropic.source,
        packaged: &host.anthropic.source,
    };
    let metadata = GatewayMetadata {
        cost: &host.anthropic.map,
    };
    let bridge = GatewayBridge::new(&metadata);
    let native_seams = MessagesNativeCallSeams {
        selector: &parts.selector,
        provider: &host.anthropic,
        bridge: &bridge,
        cache: &parts.cache,
        mcp,
        catalogs: &catalogs,
    };
    let answered = MessagesPublicDispatch {
        native: &native_seams,
    }
    .dispatch::<GatewayMessagesConfig, GatewayNativePort>(&input, &port)
    .await
    .map_err(|error| render::failure(context.dispatch(&error)))?;
    let result = match answered.outcome {
        MessagesNativeCallResult::Mock(message) => {
            MessagesEntryResult::Response(json_of(&message)?)
        }
        MessagesNativeCallResult::Native(result) => *result,
        MessagesNativeCallResult::Chat(call) => bridge::chat_entry(parts, host, *call).await?,
        MessagesNativeCallResult::Responses(_) => {
            return Err(render::not_built("anthropic_messages_responses"));
        }
        MessagesNativeCallResult::Mcp(_) => {
            return Err(render::not_built("anthropic_messages_mcp"));
        }
    };
    let resumed = continuation
        .resume(MessagesDispatchOutcome::Returned(result))
        .map_err(|error| render::failure(context.execute(&error)))?;
    render::entry(resumed, errors)
}

// The prepared final dispatch as B1134 binds it: the named arguments typed, the rest handed on in order.
fn dispatch_input(
    dispatch: &MessagesDispatchRequest,
    parts: &GatewayParts,
) -> Result<MessagesDispatchInput, MessagesCallError> {
    let mut forwarded = dispatch.kwargs.clone();
    // the pipeline's own marker: B1134 refuses a forwarded is_async, and this call is already the async one
    forwarded.shift_remove("is_async");
    let container = forwarded.shift_remove("container").filter(is_present);
    let request = MessagesNativeRequest {
        model: dispatch.model.clone(),
        messages: dispatch.messages.clone(),
        max_tokens: Some(dispatch.max_tokens),
        metadata: dispatch.metadata.clone().filter(is_present),
        stop_sequences: sequence(dispatch.stop_sequences.clone())?,
        stream: dispatch.stream.unwrap_or(false),
        system: dispatch.system.clone().filter(is_present),
        temperature: number::<f64>(dispatch.temperature.clone(), "temperature")?,
        thinking: dispatch.thinking.clone().filter(is_present),
        tool_choice: dispatch.tool_choice.clone().filter(is_present),
        tools: dispatch.tools.clone(),
        top_k: number::<i64>(dispatch.top_k.clone(), "top_k")?,
        top_p: number::<f64>(dispatch.top_p.clone(), "top_p")?,
        container,
        api_base: dispatch.api_base.clone(),
        custom_llm_provider: dispatch.custom_llm_provider.clone(),
        presanitized: dispatch.presanitized,
        api_key: dispatch.api_key.clone(),
        client: dispatch.client.clone(),
    };
    Ok(MessagesDispatchInput {
        request: Some(request),
        settings: parts.settings,
        forwarded,
    })
}

// anthropic_messages' declared arguments from their keys; every other key stays a kwarg in the data's order.
fn entry_request(
    data: JsonMap,
    default_max_tokens: i64,
) -> Result<MessagesEntryRequest, MessagesCallError> {
    let mut fields = fields_of(data)?;
    let max_tokens = match fields.shift_remove("max_tokens") {
        None | Some(Json::Null) => default_max_tokens,
        Some(value) => typed(value, "max_tokens")?,
    };
    Ok(MessagesEntryRequest {
        max_tokens,
        messages: required(&mut fields, "messages")?,
        model: required(&mut fields, "model")?,
        metadata: present(&mut fields, "metadata"),
        stop_sequences: present(&mut fields, "stop_sequences"),
        stream: optional(&mut fields, "stream")?,
        system: present(&mut fields, "system"),
        temperature: present(&mut fields, "temperature"),
        thinking: present(&mut fields, "thinking"),
        tool_choice: present(&mut fields, "tool_choice"),
        tools: optional(&mut fields, "tools")?,
        top_k: present(&mut fields, "top_k"),
        top_p: present(&mut fields, "top_p"),
        api_key: optional::<String>(&mut fields, "api_key")?.map(SecretString::from),
        api_base: optional(&mut fields, "api_base")?,
        client: None,
        custom_llm_provider: optional(&mut fields, "custom_llm_provider")?,
        kwargs: fields,
    })
}

fn fields_of(data: JsonMap) -> Result<IndexMap<String, Json>, MessagesCallError> {
    let mut fields = IndexMap::with_capacity(data.len());
    for (name, value) in data {
        let value: Json = serde_json::from_value(value)
            .map_err(|error| render::plain(format!("the field {name} is not JSON: {error}")))?;
        fields.insert(name, value);
    }
    Ok(fields)
}

// absent or null takes the declared default; an explicit 0, "" or [] is kept
fn present(fields: &mut IndexMap<String, Json>, name: &str) -> Option<Json> {
    fields.shift_remove(name).filter(is_present)
}

const fn is_present(value: &Json) -> bool {
    !matches!(value, Json::Null)
}

fn optional<T: DeserializeOwned>(
    fields: &mut IndexMap<String, Json>,
    name: &'static str,
) -> Result<Option<T>, MessagesCallError> {
    match fields.shift_remove(name) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => typed(value, name).map(Some),
    }
}

fn required<T: DeserializeOwned>(
    fields: &mut IndexMap<String, Json>,
    name: &'static str,
) -> Result<T, MessagesCallError> {
    match fields.shift_remove(name) {
        None | Some(Json::Null) => Err(field_error(name, "is required")),
        Some(value) => typed(value, name),
    }
}

fn typed<T: DeserializeOwned>(value: Json, name: &'static str) -> Result<T, MessagesCallError> {
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|_error| field_error(name, "has the wrong type"))
}

fn sequence(value: Option<Json>) -> Result<Option<Vec<String>>, MessagesCallError> {
    match value.filter(is_present) {
        None => Ok(None),
        Some(value) => typed(value, "stop_sequences").map(Some),
    }
}

fn number<T: DeserializeOwned>(
    value: Option<Json>,
    name: &'static str,
) -> Result<Option<T>, MessagesCallError> {
    match value.filter(is_present) {
        None => Ok(None),
        Some(value) => typed(value, name).map(Some),
    }
}

fn field_error(name: &'static str, what: &'static str) -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status: Some(400_u16),
        message: format!("the field {name} {what}"),
        error_type: None,
        param: Some(name.to_owned()),
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
    }))
}

fn json_of<T: Serialize>(value: &T) -> Result<Json, MessagesCallError> {
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            render::plain(format!(
                "the anthropic messages answer is not JSON: {error}"
            ))
        })
}

fn text_field(data: &JsonMap, name: &str) -> Option<String> {
    data.get(name)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}
