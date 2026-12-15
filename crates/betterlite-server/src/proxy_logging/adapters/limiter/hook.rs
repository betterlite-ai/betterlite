use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::rate_limit_usage::TokenRateLimitType;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::post_call_settlement::failure_hook::FailureHook;
use betterlite_rate_limit::post_call_settlement::success_hook::SuccessHook;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_rate_limit::usage_resolution::Usage;
use betterlite_server_ops::hooks::rate_limit_pre_call::{
    LimiterSelection, RateLimitGateRequest, RateLimitPreCallGate, RequestRateLimitState,
};

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::guardrails::pre_call_hook::walk::ports::EndpointPreCallHook;
use crate::proxy_logging::adapters::limiter::convert::{
    batch_response_view, cap_endpoint, hidden_additional_headers, read_request_data,
    response_has_hidden_params, write_hidden_headers, write_request_data,
};
use crate::proxy_logging::adapters::limiter::error::{gate_error, proxy_error};
use crate::proxy_logging::adapters::limiter::shared::{CLASS_NAME, HookShared};

// _PROXY_MaxParallelRequestsHandler_v3: one object is both the proxy callback and the endpoint pre-call hook
pub struct V3Hook {
    pub shared: Arc<HookShared>,
}

#[async_trait]
impl EndpointPreCallHook for V3Hook {
    async fn pre_call_with_endpoint(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: CallType,
        endpoint_type: EndpointType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let call_id = data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let slot = self.shared.stashes.claim(call_id.as_deref());
        let mut request_data = match read_request_data(data) {
            Ok(request) => request,
            Err(error) => {
                let _removed = self.shared.stashes.remove(call_id.as_deref());
                return Err(proxy_error(500, error.to_string(), BTreeMap::new()));
            }
        };
        let state = RequestRateLimitState { stash: slot };
        let gate = RateLimitPreCallGate {
            selection: LimiterSelection::V3(Arc::clone(&self.shared.limiter)),
        };
        let request = RateLimitGateRequest {
            auth: user_api_key_dict,
            data: &mut request_data,
            call_type,
            endpoint: cap_endpoint(endpoint_type),
            state: &state,
        };
        if let Err(error) = gate.pre_call(request).await {
            let _removed = self.shared.stashes.remove(call_id.as_deref());
            return Err(gate_error(error));
        }
        if let Err(error) = write_request_data(&request_data, data) {
            let _removed = self.shared.stashes.remove(call_id.as_deref());
            return Err(proxy_error(500, error.to_string(), BTreeMap::new()));
        }
        Ok(PreCallReturn::Unchanged)
    }
}

#[async_trait]
impl ProxyCallback for V3Hook {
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
        call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        self.pre_call_with_endpoint(user_api_key_dict, data, call_type, EndpointType::Generic)
            .await
    }

    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let call_id = data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let slot = self.shared.stashes.slot(call_id.as_deref());
        let mut updated = response;
        self.settle_success(&slot, call_id.as_deref(), &mut updated)
            .await;
        self.shared.stashes.finish_success(call_id.as_deref(), true);
        Ok(Some(updated))
    }

    async fn post_call_failure(
        &self,
        request_data: &mut JsonMap,
        _original_exception: &ProxyHookError,
        _user_api_key_dict: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        let call_id = request_data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let slot = self.shared.stashes.remove(call_id.as_deref());
        let combined = request_data.get("combined_usage_object").and_then(|value| {
            let JsonValue::Object(_) = value else {
                return None;
            };
            serde_json::from_value::<Usage>(value.clone()).ok()
        });
        let event = FailureHook {
            stash: &slot,
            combined_usage: combined.as_ref(),
            rate_limit_type: TokenRateLimitType::Total,
            window_size: self.shared.window_size,
        };
        self.shared
            .settlement()
            .post_call_failure_hook(&event)
            .await;
        Ok(FailureReply::Original)
    }
}

impl V3Hook {
    async fn settle_success(
        &self,
        slot: &RequestStashSlot,
        call_id: Option<&str>,
        response: &mut JsonValue,
    ) {
        let batch = batch_response_view(response);
        let has_headers = response_has_hidden_params(response)
            && slot.get().is_some_and(|stash| {
                let state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.rate_limit_response.is_some()
            });
        let mut headers = has_headers.then(|| hidden_additional_headers(response));
        let hook = SuccessHook {
            stash: slot,
            call_id,
            response: batch.as_ref(),
        };
        if let Some(additional) = headers.as_mut() {
            self.shared
                .settlement()
                .post_call_success_hook(&hook, Some(additional))
                .await;
        } else {
            self.shared
                .settlement()
                .post_call_success_hook(&hook, None)
                .await;
        }
        if let Some(additional) = headers
            && let Err(error) = write_hidden_headers(response, &additional)
        {
            tracing::warn!(%error, "the limiter response headers could not be written");
        }
    }
}
