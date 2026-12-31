use std::sync::{Arc, Mutex, Weak};

use super::entry_error::{GatewayEntryError, failure_outcome};
use super::host::GatewayHost;
use super::policies::{GatewayBridge, GatewayBridgeCapabilities, GatewayMetadata};
use super::port::{GatewayNativePort, NativeRequest};
use super::{GatewayMessagesConfig, GatewayParts, bridge, projection, render};
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::error::MessagesNativeCallError;
use betterlite_core::api::messages_native_call::records::{
    MessagesNativeCallResult, MessagesNativeRequest,
};
use betterlite_core::api::messages_native_call::seams::{McpExpansion, MessagesNativeCallSeams};
use betterlite_core::api::messages_native_execute::dispatch::{
    MessagesDispatchOutcome, MessagesDispatchRequest,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::pipeline::{self, MessagesEntryOutcome};
use betterlite_core::api::messages_native_execute::seams::{
    MessagesEntrySeams, MessagesInterceptor,
};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;
use betterlite_redact::secret::Redactor;
use serde::Serialize;

// the gateway pieces one /v1/messages call reaches, with the pre-call state its chat bridge posts a failure on
struct GatewayCall<'call> {
    parts: &'call GatewayParts,
    host: &'call GatewayHost,
    logging: Option<Arc<Mutex<LoggingState>>>,
}

// the hooks one call's entry runs: the route's interceptors and the deployment callbacks' pre-request and search hooks
pub(super) struct EntryHooks<'hooks> {
    pub(super) interceptors: &'hooks [Arc<dyn MessagesInterceptor>],
    pub(super) sdk: &'hooks SdkHooks,
}

pub(super) async fn dispatch_with(
    parts: &GatewayParts,
    hooks: EntryHooks<'_>,
    mcp: &(dyn McpExpansion + Send + Sync),
    data: JsonMap,
    logging: Option<Arc<Mutex<LoggingState>>>,
) -> Result<MessagesOutcome, MessagesCallError> {
    let model = text_field(&data, "model").unwrap_or_default();
    let provider = text_field(&data, "custom_llm_provider");
    let (context, errors) = tracking(&parts.redactor, &model, provider.as_deref());
    let host = parts
        .host
        .as_ref()
        .map_err(|error| render::plain(error.to_string()))?;
    let request = projection::entry_request(data, parts.settings.default_max_tokens)?;
    let seams = MessagesEntrySeams {
        cache: &parts.cache,
        provider_resolution: &host.anthropic,
        pre_request_hooks: &hooks.sdk.pre_request,
        search_short_circuits: &hooks.sdk.search,
        interceptors: hooks.interceptors,
        redactor: Arc::clone(&parts.redactor),
    };
    let entry_outcome = pipeline::execute(request, &seams)
        .await
        .map_err(|error| render::failure(context.execute(&error)))?;
    let continuation = match entry_outcome {
        MessagesEntryOutcome::Returned(result) => return render::entry(result, errors),
        MessagesEntryOutcome::Dispatch(continuation) => continuation,
    };
    let call = GatewayCall {
        parts,
        host,
        logging,
    };
    let dispatch_result = dispatch_outcome(&call, mcp, &context, &continuation.dispatch).await?;
    let resumed = continuation
        .resume(dispatch_result)
        .map_err(|error| render::failure(context.execute(&error)))?;
    render::entry(resumed, errors)
}

async fn dispatch_outcome(
    call: &GatewayCall<'_>,
    mcp: &(dyn McpExpansion + Send + Sync),
    context: &FailureContext<'_>,
    dispatch: &MessagesDispatchRequest,
) -> Result<MessagesDispatchOutcome, MessagesCallError> {
    match native_entry(call, mcp, context, dispatch).await {
        Ok(result) => Ok(MessagesDispatchOutcome::Returned(result)),
        Err(error) => failure_outcome(error),
    }
}
fn tracking<'tracking>(
    redactor: &'tracking Arc<Redactor>,
    model: &'tracking str,
    provider: Option<&'tracking str>,
) -> (FailureContext<'tracking>, render::StreamErrors) {
    let context = FailureContext {
        model,
        provider,
        redactor,
    };
    let errors = render::StreamErrors {
        model: model.to_owned(),
        provider: provider.map(str::to_owned),
        redactor: Arc::clone(redactor),
    };
    (context, errors)
}
async fn native_entry(
    call: &GatewayCall<'_>,
    mcp: &(dyn McpExpansion + Send + Sync),
    context: &FailureContext<'_>,
    dispatch: &MessagesDispatchRequest,
) -> Result<MessagesEntryResult, GatewayEntryError> {
    let (parts, host) = (call.parts, call.host);
    let input = dispatch_input(dispatch, parts)?;
    let port = GatewayNativePort {
        host: parts.host.clone().map(|ready| NativeRequest {
            host: ready,
            logging: call.logging.clone(),
            shared: Weak::clone(&parts.shared),
        }),
    };
    let catalogs = CatalogSources {
        patterns: &host.anthropic.patterns,
        runtime: &host.anthropic.source,
        packaged: &host.anthropic.source,
    };
    let metadata = GatewayMetadata {
        cost: &host.anthropic.map,
    };
    let bridge = GatewayBridge {
        capabilities: GatewayBridgeCapabilities {
            metadata: &metadata,
        },
    };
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
    .dispatch::<GatewayMessagesConfig, GatewayNativePort<NativeRequest>>(&input, &port)
    .await
    .map_err(|error| dispatch_failure(context, error))?;
    outcome_entry(call, answered.outcome)
        .await
        .map_err(GatewayEntryError::Classified)
}
fn dispatch_failure(
    context: &FailureContext<'_>,
    error: MessagesDispatchError,
) -> GatewayEntryError {
    match error {
        MessagesDispatchError::Native(MessagesNativeCallError::Native(failure)) => {
            GatewayEntryError::Native(failure)
        }
        MessagesDispatchError::NotProjected
        | MessagesDispatchError::Bypassed
        | MessagesDispatchError::Native(
            MessagesNativeCallError::Metadata(_)
            | MessagesNativeCallError::Cache(_)
            | MessagesNativeCallError::Options(_)
            | MessagesNativeCallError::Transform(_)
            | MessagesNativeCallError::Resolution(_)
            | MessagesNativeCallError::Bridge(_)
            | MessagesNativeCallError::Unrepresentable { .. },
        ) => GatewayEntryError::Classified(render::failure(context.dispatch(&error))),
    }
}
async fn outcome_entry(
    call: &GatewayCall<'_>,
    outcome: MessagesNativeCallResult,
) -> Result<MessagesEntryResult, MessagesCallError> {
    match outcome {
        MessagesNativeCallResult::Mock(message) => {
            Ok(MessagesEntryResult::Response(json_of(&message)?))
        }
        MessagesNativeCallResult::Native(result) => Ok(*result),
        MessagesNativeCallResult::Chat(chat) => {
            let logging = call.logging.clone();
            bridge::chat_entry(call.parts, call.host, *chat, logging).await
        }
        MessagesNativeCallResult::Responses(_) => {
            let error = DispatchError::NotBuilt {
                entry: "anthropic_messages_responses",
            };
            Err(render::plain(error.to_string()))
        }
        MessagesNativeCallResult::Mcp(_) => {
            let error = DispatchError::NotBuilt {
                entry: "anthropic_messages_mcp",
            };
            Err(render::plain(error.to_string()))
        }
    }
}
fn dispatch_input(
    dispatch: &MessagesDispatchRequest,
    parts: &GatewayParts,
) -> Result<MessagesDispatchInput, MessagesCallError> {
    let mut forwarded = dispatch.kwargs.clone();
    // the pipeline's own marker: B1134 refuses a forwarded is_async, and this call is already the async one
    forwarded.shift_remove("is_async");
    let container = forwarded
        .shift_remove("container")
        .filter(|value| !matches!(value, Json::Null));
    let request = native_request(dispatch, container)?;
    Ok(MessagesDispatchInput {
        request: Some(request),
        settings: parts.settings,
        forwarded,
    })
}
fn native_request(
    dispatch: &MessagesDispatchRequest,
    container: Option<Json>,
) -> Result<MessagesNativeRequest, MessagesCallError> {
    Ok(MessagesNativeRequest {
        model: dispatch.model.clone(),
        messages: dispatch.messages.clone(),
        max_tokens: Some(dispatch.max_tokens),
        metadata: dispatch
            .metadata
            .clone()
            .filter(|value| !matches!(value, Json::Null)),
        stop_sequences: projection::number::<Vec<String>>(
            dispatch.stop_sequences.clone(),
            "stop_sequences",
        )?,
        stream: dispatch.stream.unwrap_or(false),
        system: dispatch
            .system
            .clone()
            .filter(|value| !matches!(value, Json::Null)),
        temperature: projection::number::<f64>(dispatch.temperature.clone(), "temperature")?,
        thinking: dispatch
            .thinking
            .clone()
            .filter(|value| !matches!(value, Json::Null)),
        tool_choice: dispatch
            .tool_choice
            .clone()
            .filter(|value| !matches!(value, Json::Null)),
        tools: dispatch.tools.clone(),
        top_k: projection::number::<i64>(dispatch.top_k.clone(), "top_k")?,
        top_p: projection::number::<f64>(dispatch.top_p.clone(), "top_p")?,
        container,
        api_base: dispatch.api_base.clone(),
        custom_llm_provider: dispatch.custom_llm_provider.clone(),
        presanitized: dispatch.presanitized,
        api_key: dispatch.api_key.clone(),
        client: dispatch.client.clone(),
    })
}
fn json_of<T>(value: &T) -> Result<Json, MessagesCallError>
where
    T: Serialize,
{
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
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}
