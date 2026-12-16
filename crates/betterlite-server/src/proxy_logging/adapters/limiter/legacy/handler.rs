use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::auth_limit_inputs::deployment::DeploymentLimitCatalog;
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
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
use sha2::{Digest as _, Sha256};

use super::super::convert::write_hidden_headers;
use super::super::error::proxy_error;
use super::catalog::HandleDeploymentLimitCatalog;
use super::events;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::proxy_logging::adapters::limiter::legacy::CLASS_NAME;

pub(super) const RATE_LIMIT_REJECTION_MESSAGE: &str =
    "too many concurrent requests are in flight; retry when an active request finishes";
const REJECTION_TOKEN_HEADER: &str = "x-betterlite-legacy-limiter-rejection-token";

pub struct LegacyHandler {
    pub(super) admission: LegacyAdmission,
    pub(super) counters: Arc<dyn CounterCache>,
    pub(super) catalog: Arc<HandleDeploymentLimitCatalog>,
    pub(super) rejection_secret: String,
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
        let call_id = match data.get("litellm_call_id") {
            Some(JsonValue::String(call_id)) => call_id.clone(),
            Some(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_),
            )
            | None => String::new(),
        };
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
        outcome.map_err(|error| admission_error(error, &self.rejection_secret, &call_id))?;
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
        let metadata = events::success_metadata(&event.litellm_metadata);
        let model_group = events::model_group(&call);
        let response = events::completion_response(&call.response);
        let limit_catalog: &(dyn DeploymentLimitCatalog + Sync) = self.catalog.as_ref();
        let success = SuccessEvent {
            metadata,
            end_user: events::text_field(call.call_details.get("user")),
            model_group,
            response,
            limit_catalog: Some(limit_catalog),
            parent_otel_span: None,
        };
        log_success_event(&self.admission.handler, self.counters.as_ref(), &success).await;
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let (user_api_key, global_max_parallel_requests) =
            events::failure_metadata(&event.litellm_metadata);
        let message = events::failure_message(&event.payload).unwrap_or_default();
        let exception = if rejection_marked(&self.rejection_secret, event.payload.as_ref()) {
            CommonProxyErrors::MaxParallelRequestLimitReached.as_str()
        } else {
            message
        };
        let failure = FailureEvent {
            user_api_key,
            global_max_parallel_requests,
            exception,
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

fn rejection_marked(secret: &str, payload: &StandardLoggingPayload) -> bool {
    let Some(headers) = payload.hidden_params.additional_headers.as_ref() else {
        return false;
    };
    let expected = rejection_token(secret, &payload.id);
    matches!(
        headers.get(REJECTION_TOKEN_HEADER),
        Some(Json::Text(token)) if token.as_str() == expected.as_str()
    )
}

fn rejection_token(secret: &str, call_id: &str) -> String {
    let mut inner = Sha256::new();
    inner.update(secret.as_bytes());
    inner.update(b":");
    inner.update(call_id.as_bytes());
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(b"legacy-limiter-rejection:");
    outer.update(secret.as_bytes());
    outer.update(inner_digest);
    hex::encode(outer.finalize())
}

fn admission_error(
    error: LegacyAdmissionError,
    rejection_secret: &str,
    call_id: &str,
) -> ProxyHookError {
    match error {
        LegacyAdmissionError::RateLimit(LegacyRateLimitError::Rejected(rejected)) => {
            let mut headers = rate_limit_headers(rejected.headers.as_ref());
            let _previous = headers.insert(
                String::from(REJECTION_TOKEN_HEADER),
                rejection_token(rejection_secret, call_id),
            );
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
