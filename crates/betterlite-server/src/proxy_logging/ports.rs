pub mod batch;

use std::collections::BTreeMap;
use std::future::ready;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_stream_logging::seams::ReportedFailure;
use betterlite_core::api::messages_stream_logging::slots::{HookFailure, PostCallFailureHook};
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redis::redis_cache::RedisCache;
use futures_util::future::BoxFuture;

use crate::api::proxy_endpoint_support::{
    DisconnectRelease, ParallelLimiterHook, ParallelLimiterHooks,
};
use crate::failure_hook::hook::{FailureHookInput, FailureKey};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::post_call_hooks::chunk::StreamingChunkCall;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::state::route_hooks;
use crate::proxy_logging::state::{FailureCall, ProxyLogging};
use crate::stream_chunks::StreamItem;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;

pub struct ChunkCall<'call> {
    pub chunk: StreamingChunkCall<'call>,
    pub capabilities: &'call CallbackCapabilities,
}

pub struct DuringCall<'call> {
    pub data: &'call mut JsonMap,
    pub key: &'call UserAPIKeyAuth,
    pub call_type: HookCallType,
    pub capabilities: &'call CallbackCapabilities,
}

pub struct SuccessCall<'call> {
    pub data: &'call mut JsonMap,
    pub key: &'call UserAPIKeyAuth,
    pub response: JsonValue,
    pub capabilities: &'call CallbackCapabilities,
}

pub struct PreCall<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: Option<JsonMap>,
    pub call_type: HookCallType,
    pub endpoint_type: EndpointType,
    pub callbacks: &'call [Arc<dyn ProxyCallback>],
}

pub struct HeadersCall<'call> {
    pub data: &'call JsonMap,
    pub key: &'call UserAPIKeyAuth,
    pub response: &'call JsonValue,
    pub request_headers: Option<&'call BTreeMap<String, String>>,
    pub capabilities: &'call CallbackCapabilities,
}

pub trait ProxyHooks: Send + Sync {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>>;

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>>;

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>>;

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>>;

    // ast-grep-ignore: no-long-names - the name LiteLLM's route calls it by
    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>>;

    // async_post_call_streaming_hook; only LiveProxyHooks runs the callbacks, a recording stand-in hands the chunk back
    fn post_call_streaming_hook<'call>(
        &'call self,
        call: ChunkCall<'call>,
    ) -> BoxFuture<'call, Result<StreamItem, ProxyHookError>> {
        Box::pin(ready(Ok(call.chunk.response)))
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>);
}

pub type SuccessFuture<'call> = BoxFuture<'call, Result<JsonValue, ProxyHookError>>;

pub trait RequestStatusWriter: Send + Sync {
    fn update_request_status<'call>(
        &'call self,
        call_id: &'call str,
        status: RequestStatus,
    ) -> BoxFuture<'call, ()>;
}

pub trait ScheduledAlertTasks: Send + Sync {
    fn start_daily_report(&self);
    fn start_hanging_request_check(&self);
    fn start_deprecation_check(&self);
}

pub trait RedisAttachment: Send + Sync {
    fn attach_redis(&self, redis: Arc<RedisCache>);
}

pub struct LoggingPostCallFailure {
    logging: Arc<ProxyLogging>,
    auth: UserAPIKeyAuth,
    request_data: Mutex<JsonMap>,
}

impl LoggingPostCallFailure {
    #[must_use]
    pub const fn new(
        logging: Arc<ProxyLogging>,
        auth: UserAPIKeyAuth,
        request_data: JsonMap,
    ) -> Self {
        Self {
            logging,
            auth,
            request_data: Mutex::new(request_data),
        }
    }
}

#[async_trait]
impl PostCallFailureHook for LoggingPostCallFailure {
    async fn post_call_failure(
        &self,
        original_exception: &ReportedFailure,
    ) -> Result<(), HookFailure> {
        let mut data = take(
            &mut *self
                .request_data
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let answered = route_hooks::post_call_failure_hook(
            &self.logging,
            FailureCall {
                request_data: &mut data,
                error: &ProxyHookError::Other(original_exception.message.clone()),
                auth: &self.auth,
                key: FailureKey {
                    request_route: None,
                    team_id: None,
                    logged_key_metadata: JsonMap::new(),
                },
                error_type: None,
                route: None,
                traceback: None,
                logging: None,
            },
        )
        .await;
        // a proxy HTTPException has no client left to reach after the stream detached
        answered.map_or(Ok(()), |_exception| Err(HookFailure::Http))
    }
}

// only the v3 limiter releases a slot on disconnect, so the legacy limiter's port answers none
pub struct LimiterReleasePort<Handler> {
    handler: Option<Handler>,
}

impl<Handler> LimiterReleasePort<Handler> {
    #[must_use]
    pub const fn v3(handler: Handler) -> Self {
        Self {
            handler: Some(handler),
        }
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the legacy limiter names this constructor
    pub const fn older() -> Self {
        Self { handler: None }
    }
}

impl<Handler> ParallelLimiterHooks for LimiterReleasePort<Handler>
where
    Handler: DisconnectRelease,
{
    type Handler = Handler;

    fn parallel_request_limiter(&self) -> Option<ParallelLimiterHook<'_, Handler>> {
        self.handler.as_ref().map(ParallelLimiterHook::V3)
    }
}
