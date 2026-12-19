use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::post_call_hooks::chunk::StreamingChunkCall;
use crate::proxy_logging::ports::{
    ChunkCall, DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall,
};
use crate::proxy_logging::state::callbacks;
use crate::proxy_logging::state::{FailureCall, ProxyLogging};
use crate::stream_chunks::StreamItem;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;

async fn hook_sources(
    logging: &ProxyLogging,
) -> Option<(Arc<dyn ProxyHooks>, Vec<Arc<dyn ProxyCallback>>)> {
    let hooks = logging
        .hooks
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    Some((hooks, callbacks::callbacks(logging).await))
}

async fn hook_service(
    logging: &ProxyLogging,
) -> Option<(Arc<dyn ProxyHooks>, Arc<CallbackCapabilities>)> {
    let (hooks, listed) = hook_sources(logging).await?;
    Some((hooks, logging.core.capability_cache.capabilities(&listed)))
}

pub async fn pre_call_hook(
    logging: &ProxyLogging,
    key: &UserAPIKeyAuth,
    data: Option<JsonMap>,
    call_type: HookCallType,
    endpoint_type: EndpointType,
) -> Result<Option<JsonMap>, ProxyHookError> {
    let Some((hooks, listed)) = hook_sources(logging).await else {
        return Ok(data);
    };
    hooks
        .pre_call_hook(PreCall {
            key,
            data,
            call_type,
            endpoint_type,
            callbacks: &listed,
        })
        .await
}

type DuringHookResult = Result<(), ProxyHookError>;

pub async fn during_call_hook(
    logging: &ProxyLogging,
    body: &mut JsonMap,
    key: &UserAPIKeyAuth,
    call_type: HookCallType,
) -> DuringHookResult {
    let Some((hooks, capabilities)) = hook_service(logging).await else {
        return Ok(());
    };
    hooks
        .during_call_hook(DuringCall {
            data: body,
            key,
            call_type,
            capabilities: capabilities.as_ref(),
        })
        .await
}

pub async fn post_call_success_hook(
    logging: &ProxyLogging,
    data: &mut JsonMap,
    key: &UserAPIKeyAuth,
    response: JsonValue,
) -> Result<JsonValue, ProxyHookError> {
    let Some((hooks, listed)) = hook_sources(logging).await else {
        return Ok(response);
    };
    let capabilities = logging.core.capability_cache.capabilities(&listed);
    hooks
        .post_call_success_hook(SuccessCall {
            data,
            key,
            response,
            capabilities: capabilities.as_ref(),
        })
        .await
}

// ast-grep-ignore: no-long-names - the name LiteLLM's route calls it by
pub async fn post_call_response_headers_hook(
    logging: &ProxyLogging,
    data: &JsonMap,
    key: &UserAPIKeyAuth,
    response: &JsonValue,
    request_headers: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let Some((hooks, capabilities)) = hook_service(logging).await else {
        return BTreeMap::new();
    };
    hooks
        .post_call_response_headers_hook(HeadersCall {
            data,
            key,
            response,
            request_headers,
            capabilities: &capabilities,
        })
        .await
}

// async_post_call_streaming_hook over the callbacks listed now; without a hooks service the chunk goes on as it came
pub async fn post_call_streaming_hook(
    logging: &ProxyLogging,
    chunk: StreamingChunkCall<'_>,
) -> Result<StreamItem, ProxyHookError> {
    let Some((hooks, capabilities)) = hook_service(logging).await else {
        return Ok(chunk.response);
    };
    hooks
        .post_call_streaming_hook(ChunkCall {
            chunk,
            capabilities: &capabilities,
        })
        .await
}

pub async fn post_call_failure_hook(
    logging: &ProxyLogging,
    call: FailureCall<'_>,
) -> Option<HttpException> {
    let (hooks, listed) = hook_sources(logging).await?;
    let FailureCall {
        request_data,
        error,
        auth,
        key,
        error_type,
        route,
        traceback,
        logging: failure_logging,
    } = call;
    hooks
        .post_call_failure_hook(FailureHookInput {
            request_data,
            error,
            auth,
            key,
            error_type,
            route,
            traceback,
            logging: failure_logging,
            callbacks: &listed,
        })
        .await
}

// LiteLLM's method awaits the write and its callers wrap it in create_task
pub async fn update_request_status(logging: &ProxyLogging, call_id: &str, status: RequestStatus) {
    let stored = logging
        .request_status_writer
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(writer) = stored else {
        return;
    };
    writer.update_request_status(call_id, status).await;
}
