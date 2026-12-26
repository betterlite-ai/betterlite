use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::request_quota_view::RequestQuotaViewExt;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::rate_limit_usage::TokenRateLimitType;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::dynamic_admission::admission::{
    AdmissionKey, AttributionProviderResolver, DynamicAdmission,
};
use betterlite_rate_limit::dynamic_admission::hook::PreCallError;
use betterlite_rate_limit::dynamic_admission::limiter_port::AssemblyLimiter;
use betterlite_rate_limit::dynamic_callbacks::{
    self, LogSuccessEvent, PriorityMetadata, ResponseHeaders,
};
use betterlite_rate_limit::dynamic_priority::handler::DynamicRateLimitHandler;
use betterlite_rate_limit::post_call_settlement::settlement::PostCallSettlement;
use betterlite_rate_limit::post_call_settlement::success_hook::SuccessHook;
use betterlite_rate_limit::reconciliation_operations::success_event::SuccessResponse;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_rate_limit::usage_resolution::ResponseObject;

use super::LimiterInputs;
use crate::app::callbacks::catalog::prometheus::router::LiveRouterPorts;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::pass_through_logging::provider_dispatch::shaping::body::object_from_map;
use crate::proxy_logging::adapters::limiter::convert::{
    batch_response_view, hidden_additional_headers, response_has_hidden_params, response_usage,
    write_hidden_headers,
};
use crate::proxy_logging::adapters::limiter::error::{
    ConvertError, proxy_error, rate_limited_error, unverifiable_error,
};
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use crate::proxy_logging::v3_limiter::hook_ports::router_ports::{
    HandleDeploymentSnapshot, HandleModelGroups, HandleProviderResolution,
};
use crate::proxy_logging::v3_limiter::owned::{OwnedLimiter, owned_limiter};

pub const CLASS_NAME: &str = "_PROXY_DynamicRateLimitHandlerV3";

// _PROXY_DynamicRateLimitHandlerV3: one object is the proxy hook and the token-accounting logger
pub struct DynamicHookV3 {
    pub admission: DynamicAdmission<LiveRouterPorts>,
    // the handler's own v3_limiter, whose counters and settlement the post-call side reads
    pub limiter: OwnedLimiter,
    // LiteLLM keeps the request stash in a context variable; here it waits under the call id until the request settles
    pub stashes: Arc<RequestStashes>,
    pub token_type: TokenRateLimitType,
}

// the arm's order: the handler and its v3 limiter over the internal usage cache first, then update_variables hands it the router
pub(crate) fn build(inputs: &LimiterInputs, llm_router: Arc<LiveRouterPorts>) -> DynamicHookV3 {
    let model_groups = Arc::new(HandleModelGroups {
        router: Arc::clone(&inputs.router),
    });
    let limiter = owned_limiter(
        inputs.settings,
        Arc::clone(&inputs.usage_cache),
        model_groups,
    );
    let usage_cache = Arc::new(UsageCachePorts {
        cache: Arc::clone(&inputs.usage_cache),
    });
    let policy = inputs.policy.clone();
    let window_size = inputs.settings.window_size;
    let mut handler = DynamicRateLimitHandler::new(usage_cache, None, policy, window_size);
    handler.update_variables(llm_router);
    let admission = DynamicAdmission {
        limiter: Arc::new(AssemblyLimiter {
            assembly: Arc::clone(&limiter.assembly),
        }),
        handler,
        providers: Arc::new(AttributionProviderResolver {
            native: Arc::new(HandleProviderResolution {
                router: Arc::clone(&inputs.router),
            }),
            router: Some(Arc::new(HandleDeploymentSnapshot {
                router: Arc::clone(&inputs.router),
            })),
        }),
    };
    DynamicHookV3 {
        admission,
        limiter,
        stashes: Arc::clone(&inputs.stashes),
        token_type: inputs.token_type,
    }
}

#[async_trait]
impl ProxyCallback for DynamicHookV3 {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.post_call.success = true;
        hooks.post_call.failure = true;
        hooks
    }

    fn class_name(&self) -> &str {
        CLASS_NAME
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn pre_call(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        // LiteLLM returns before claim_request_stash_for_data when the body names no model
        if !data.contains_key("model") {
            return Ok(PreCallReturn::Unchanged);
        }
        let call_id = data.get("litellm_call_id").and_then(JsonValue::as_str);
        let request = object_from_map(data).map_err(|source| {
            proxy_error(500, ConvertError::Read(source).to_string(), BTreeMap::new())
        })?;
        let quota = user_api_key_dict.request_quota_view();
        let key = AdmissionKey {
            team_metadata: quota.team_metadata,
            key_metadata: quota.metadata,
            parent_otel_span: quota.parent_otel_span.cloned(),
        };
        let stash = self.stashes.claim(call_id);
        let admitted = self.admission.pre_call(&key, &request, call_type, &stash);
        if let Err(error) = admitted.await {
            let _released = self.stashes.remove(call_id);
            return Err(pre_call_error(error));
        }
        Ok(PreCallReturn::Unchanged)
    }

    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let call_id = data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let slot = self.stashes.slot(call_id.as_deref());
        let mut updated = response;
        self.settle_success(&slot, call_id.as_deref(), user_api_key_dict, &mut updated)
            .await;
        self.stashes.finish_success(call_id.as_deref(), true);
        Ok(Some(updated))
    }

    // LiteLLM overrides no failure hook, but here the stash would outlive a request that fails after admission
    async fn post_call_failure(
        &self,
        request_data: &mut JsonMap,
        _original_exception: &ProxyHookError,
        _user_api_key_dict: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        let call_id = request_data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str);
        let _released = self.stashes.remove(call_id);
        Ok(FailureReply::Original)
    }
}

impl DynamicHookV3 {
    fn settlement(&self) -> PostCallSettlement<'_> {
        let assembly = &self.limiter.assembly;
        PostCallSettlement {
            gauges: assembly.gauges.as_ref(),
            adjustments: assembly.adjustments.as_ref(),
            batch_store: self.limiter.batch_store.as_ref(),
        }
    }

    // the v3 limiter's header block, then the priority and version headers when the response carries hidden params
    async fn settle_success(
        &self,
        slot: &RequestStashSlot,
        call_id: Option<&str>,
        auth: Option<&UserAPIKeyAuth>,
        response: &mut JsonValue,
    ) {
        let batch = batch_response_view(response);
        let hook = SuccessHook {
            stash: slot,
            call_id,
            response: batch.as_ref(),
        };
        let quota = auth.map(RequestQuotaViewExt::request_quota_view);
        let no_metadata = BTreeMap::new();
        let priority = PriorityMetadata {
            team_metadata: quota.as_ref().and_then(|view| view.team_metadata),
            key_metadata: quota.as_ref().map_or(&no_metadata, |view| view.metadata),
        };
        let hidden = response_has_hidden_params(response);
        let mut headers = AdditionalHeaders::new();
        let target = if hidden {
            headers = hidden_additional_headers(response);
            ResponseHeaders::Hidden(&mut headers)
        } else {
            ResponseHeaders::WithoutHiddenParams(&mut headers)
        };
        dynamic_callbacks::post_call_success_hook(&self.settlement(), &hook, &priority, target)
            .await;
        if hidden && let Err(error) = write_hidden_headers(response, &headers) {
            tracing::warn!(%error, "the dynamic rate limiter headers could not be written");
        }
    }
}

#[async_trait]
impl CallbackLogger for DynamicHookV3 {
    fn callback_name(&self) -> &str {
        CLASS_NAME
    }

    // async_log_success_event: the model-wide and priority token counters grow by the tokens the call used
    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        let usage = response_usage(payload.response.as_ref()).map(ResponseObject::Mapping);
        let handler = &self.admission.handler;
        let success = LogSuccessEvent {
            metadata: &payload.metadata,
            model_group: payload.model_group.as_deref(),
            response: usage
                .as_ref()
                .map_or(SuccessResponse::Unmodelled, SuccessResponse::Modelled),
            rate_limit_type: self.token_type,
            window_size: handler.v3_limiter.window_size,
        };
        let adjustments = self.limiter.assembly.adjustments.as_ref();
        dynamic_callbacks::log_success_event(adjustments, &handler.policy, &success).await;
        let call_id = payload.litellm_call_id.as_deref();
        // a stream answers without post_call_success, so its logger event is the stash's last reader
        if event.stream {
            let _released = self.stashes.remove(call_id);
        } else {
            self.stashes.finish_success(call_id, false);
        }
        Ok(())
    }

    // the handler overrides no failure event, so only the stash its pre-call claimed is dropped
    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let _released = self
            .stashes
            .remove(event.payload.litellm_call_id.as_deref());
        Ok(())
    }
}

// async_pre_call_hook re-raises the 429 and the fail-closed answer, and the router read it never catches
fn pre_call_error(error: PreCallError) -> ProxyHookError {
    match error {
        PreCallError::Rejection(limited) => rate_limited_error(&limited),
        PreCallError::Unverifiable(unverifiable) => unverifiable_error(&unverifiable),
        PreCallError::ModelGroupInfo(read) => proxy_error(500, read.to_string(), BTreeMap::new()),
    }
}
