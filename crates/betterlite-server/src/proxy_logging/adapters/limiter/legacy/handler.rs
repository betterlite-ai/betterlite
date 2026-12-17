use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::auth_limit_inputs::deployment::DeploymentLimitCatalog;
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_principal_metadata::principal::logged_api_key;
use betterlite_core::routes::CallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::logging_success::recognized::MCP_TOOL_CALL_TYPE;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::legacy_admission::error::LegacyAdmissionError;
use betterlite_rate_limit::legacy_admission::{AdmissionRequest, LegacyAdmission};
use betterlite_rate_limit::legacy_completion_accounting::counter_cache::CounterCache;
use betterlite_rate_limit::legacy_completion_accounting::failure_event::{
    FailureEvent, log_failure_event,
};
use betterlite_rate_limit::legacy_completion_accounting::remaining_headers::{
    PostCallHook, post_call_success_hook,
};
use betterlite_rate_limit::legacy_completion_accounting::success_event::{
    SuccessEvent, log_success_event,
};
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::error::LegacyRateLimitError;

use super::super::convert::write_hidden_headers;
use super::super::error::proxy_error;
use super::admitted::{AdmittedCalls, Logged, Settlement};
use super::catalog::HandleDeploymentLimitCatalog;
use super::events;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::proxy_logging::adapters::limiter::legacy::CLASS_NAME;

pub(super) const RATE_LIMIT_REJECTION_MESSAGE: &str =
    "too many concurrent requests are in flight; retry when an active request finishes";

pub struct LegacyHandler {
    pub(super) admission: LegacyAdmission,
    pub(super) counters: Arc<dyn CounterCache>,
    pub(super) catalog: Arc<HandleDeploymentLimitCatalog>,
    pub(super) admitted: AdmittedCalls,
}

#[async_trait]
impl ProxyCallback for LegacyHandler {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.post_call.success = true;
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
        _call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let mut request = AdmissionRequest {
            model: data
                .get("model")
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
            metadata: metadata_from(data),
        };
        let outcome = self
            .admission
            .pre_call(user_api_key_dict, &mut request)
            .await;
        if !request.metadata.is_empty() {
            let _replaced = data.insert(
                String::from("metadata"),
                JsonValue::Object(request.metadata),
            );
        }
        let call_id = data.get("litellm_call_id").and_then(JsonValue::as_str);
        // the loggers find a request by the user_api_key in its metadata: a session token's alias, else the key hash
        let principal = events::principal_facts(user_api_key_dict);
        let key = logged_api_key(&principal);
        if let Err(error) = outcome {
            if let Some(refused_key) = key {
                self.admitted.refuse(refused_key, call_id);
            }
            return Err(admission_error(error));
        }
        if let Some(admitted_key) = key {
            self.admitted.admit(admitted_key, call_id);
        }
        Ok(PreCallReturn::Unchanged)
    }

    async fn post_call_success(
        &self,
        _data: &mut JsonMap,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        mut response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let Some(auth) = user_api_key_dict else {
            return Err(proxy_error(
                500,
                String::from("the post-call limiter needs an authenticated key"),
                BTreeMap::new(),
            ));
        };
        let principal = events::principal_facts(auth);
        let view = auth.request_quota_view();
        let mut editable = events::hidden_headers(&response);
        let hook = PostCallHook {
            principal: &principal,
            rpm_limit: view.rpm_limit,
            tpm_limit: view.tpm_limit,
            parent_otel_span: None,
            additional_headers: editable.as_mut(),
        };
        post_call_success_hook(&self.admission.handler, self.counters.as_ref(), hook)
            .await
            .map_err(|error| proxy_error(500, error.to_string(), BTreeMap::new()))?;
        let Some(updated) = editable else {
            return Ok(None);
        };
        write_hidden_headers(&mut response, &updated)
            .map_err(|error| proxy_error(500, error.to_string(), BTreeMap::new()))?;
        Ok(Some(response))
    }
}

#[async_trait]
impl CallbackLogger for LegacyHandler {
    fn callback_name(&self) -> &str {
        CLASS_NAME
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        let logged = Logged {
            call_id: events::json_text(call.call_details.get("litellm_call_id")),
            tool_call: event.payload.call_type == MCP_TOOL_CALL_TYPE,
            settlement: Settlement::Success,
        };
        let key = events::json_text(event.litellm_metadata.get("user_api_key"));
        let metadata = events::success_metadata(&event.litellm_metadata);
        let model_group = events::model_group(&call);
        let response = events::completion_response(&call.response);
        let limit_catalog: &(dyn DeploymentLimitCatalog + Sync) = self.catalog.as_ref();
        let success = SuccessEvent {
            metadata,
            end_user: events::json_text(call.call_details.get("user")).map(str::to_owned),
            model_group,
            response,
            limit_catalog: Some(limit_catalog),
            parent_otel_span: None,
        };
        log_success_event(&self.admission.handler, self.counters.as_ref(), &success).await;
        // LiteLLM settles the request count in this logger alone, so its admission ends here
        let Some(settled_key) = key else {
            self.admitted.retire(logged);
            return Ok(());
        };
        let _settled = self.admitted.settle(settled_key, logged);
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        let logged = Logged {
            call_id: Some(
                payload
                    .litellm_call_id
                    .as_deref()
                    .unwrap_or(payload.id.as_str()),
            ),
            tool_call: payload.call_type == MCP_TOOL_CALL_TYPE,
            settlement: Settlement::Failure,
        };
        let (user_api_key, global_max_parallel_requests) =
            events::failure_metadata(&event.litellm_metadata);
        let Some(key) = user_api_key else {
            // LiteLLM releases nothing without the key, but the request is over all the same
            self.admitted.retire(logged);
            return Ok(());
        };
        if !self.admitted.settle(key, logged) {
            return Ok(());
        }
        let failure = FailureEvent {
            user_api_key: Some(key),
            global_max_parallel_requests,
            // the admission count already proves admission, so the failure message must not skip the release
            exception: "",
            parent_otel_span: None,
        };
        log_failure_event(&self.admission.handler, self.counters.as_ref(), &failure).await;
        Ok(())
    }
}

fn metadata_from(data: &JsonMap) -> JsonMap {
    match data.get("metadata") {
        Some(JsonValue::Object(fields)) => fields.clone(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => JsonMap::new(),
    }
}

fn admission_error(error: LegacyAdmissionError) -> ProxyHookError {
    match error {
        LegacyAdmissionError::RateLimit(LegacyRateLimitError::Rejected(rejected)) => {
            let headers = rate_limit_headers(rejected.headers.as_ref());
            proxy_error(429, String::from(RATE_LIMIT_REJECTION_MESSAGE), headers)
        }
        failure @ (LegacyAdmissionError::RateLimit(LegacyRateLimitError::Header(_))
        | LegacyAdmissionError::Cache(_)
        | LegacyAdmissionError::LimitInputs(_)) => {
            proxy_error(500, failure.to_string(), BTreeMap::new())
        }
    }
}

fn rate_limit_headers(source: Option<&HeaderMap>) -> BTreeMap<String, String> {
    let Some(headers) = source else {
        return BTreeMap::new();
    };
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}
