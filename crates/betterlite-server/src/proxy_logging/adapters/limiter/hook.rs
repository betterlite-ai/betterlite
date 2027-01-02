use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::rate_limit_usage::TokenRateLimitType;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::post_call_settlement::failure_hook::FailureHook;
use betterlite_rate_limit::post_call_settlement::success_hook::SuccessHook;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_server_ops::hooks::rate_limit_pre_call::{
    LimiterSelection, RateLimitGateRequest, RateLimitPreCallGate, RequestRateLimitState,
};
use futures_util::StreamExt as _;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback, pass_through,
};
use crate::guardrails::pre_call_hook::walk::ports::EndpointPreCallHook;
use crate::pass_through_logging::provider_dispatch::shaping::body::object_from_map;
use crate::proxy_logging::adapters::limiter::convert::{
    batch_response_view, cap_endpoint, hidden_additional_headers, response_has_hidden_params,
    usage_from_value, write_hidden_headers,
};
use crate::proxy_logging::adapters::limiter::error::{ConvertError, gate_error, proxy_error};
use crate::proxy_logging::adapters::limiter::loggers::SuccessUsage;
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
        call_type: HookCallType,
        endpoint_type: EndpointType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let call_id = data.get("litellm_call_id").and_then(JsonValue::as_str);
        let mut request_data = object_from_map(data).map_err(|source| {
            proxy_error(500, ConvertError::Read(source).to_string(), BTreeMap::new())
        })?;
        let state = RequestRateLimitState {
            stash: self.shared.stashes.claim(call_id),
        };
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
            let _removed = self.shared.stashes.remove(call_id);
            return Err(gate_error(error));
        }
        let write_error = |error: ConvertError| {
            let _removed = self.shared.stashes.remove(call_id);
            proxy_error(500, error.to_string(), BTreeMap::new())
        };
        let encoded = serde_json::to_value(request_data)
            .map_err(ConvertError::Write)
            .map_err(write_error)?;
        let JsonValue::Object(updated) = encoded else {
            return Err(write_error(ConvertError::Shape));
        };
        self.retain_stream_usage(&updated, user_api_key_dict);
        *data = updated;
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
        hooks.streaming.iterator = self.shared.inline_success.load(Ordering::Acquire);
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
        self.pre_call_with_endpoint(user_api_key_dict, data, call_type, EndpointType::Generic)
            .await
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
        let slot = self.shared.stashes.slot(call_id.as_deref());
        let mut updated = response;
        self.settle_success(&slot, call_id.as_deref(), &mut updated)
            .await;
        if self.shared.inline_success.load(Ordering::Acquire) {
            let usage = SuccessUsage::from_hook(data, user_api_key_dict, &updated);
            usage.settle(&self.shared, false).await;
        }
        self.shared.stashes.finish_success(call_id.as_deref(), true);
        Ok(Some(updated))
    }

    fn iterator_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        let mut items = pass_through(source);
        let Some(GuardrailValue::Text(id)) = call.request_data.get("litellm_call_id") else {
            return items;
        };
        let Some(mut charge) = self
            .shared
            .stashes
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(id)
            .and_then(|entry| entry.stream.take())
        else {
            return items;
        };
        async_stream::stream! {
            while let Some(item) = items.next().await {
                let output = match item {
                    Ok(output) => output,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
                charge.record_chunk(&output);
                yield Ok(output);
            }
            charge.settle(&self.shared, true).await;
        }
        .boxed()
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
        let combined = request_data
            .get("combined_usage_object")
            .and_then(usage_from_value);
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
    // Successful streams bypass the non-streaming post-call hook.
    fn retain_stream_usage(&self, data: &JsonMap, auth: &UserAPIKeyAuth) {
        if self.shared.inline_success.load(Ordering::Acquire)
            && data.get("stream").and_then(JsonValue::as_bool) == Some(true)
            && let Some(id) = data.get("litellm_call_id").and_then(JsonValue::as_str)
        {
            let charge = SuccessUsage::from_hook(data, Some(auth), &JsonValue::Null);
            self.shared.stashes.set_stream_usage(id, charge);
        }
    }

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
