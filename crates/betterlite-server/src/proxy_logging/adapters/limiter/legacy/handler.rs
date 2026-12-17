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
use super::admissions::{
    FailureLoggerOutcome, FailureLoggerQuery, LegacyAdmissions, ReleasedAdmission, TokenRelease,
    request_token, set_request_token, strip_request_token,
};
use super::catalog::HandleDeploymentLimitCatalog;
use super::events;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::proxy_logging::adapters::limiter::legacy::CLASS_NAME;

pub(super) const RATE_LIMIT_REJECTION_MESSAGE: &str =
    "too many concurrent requests are in flight; retry when an active request finishes";

pub struct LegacyHandler {
    pub(super) admission: LegacyAdmission,
    pub(super) counters: Arc<dyn CounterCache>,
    pub(super) catalog: Arc<HandleDeploymentLimitCatalog>,
    pub(super) admissions: Arc<LegacyAdmissions>,
}

impl LegacyHandler {
    fn lookup_admission_for(
        &self,
        data: &JsonMap,
        authenticated_key: Option<&str>,
    ) -> Option<ReleasedAdmission> {
        let call_id = data.get("litellm_call_id").and_then(JsonValue::as_str);
        let metadata = data.get("metadata").and_then(JsonValue::as_object);
        let global_cap = metadata
            .and_then(|fields| fields.get("global_max_parallel_requests"))
            .and_then(JsonValue::as_i64);
        self.admissions
            .finish_failure_lookup(call_id, authenticated_key, global_cap)
    }

    fn release_failure(
        &self,
        data: &JsonMap,
        error: &ProxyHookError,
        user_api_key_dict: &UserAPIKeyAuth,
    ) -> Option<ReleasedAdmission> {
        if let ProxyHookError::Proxy(inner) = error
            && inner.code == "429"
            && inner.message == RATE_LIMIT_REJECTION_MESSAGE
        {
            return None;
        }
        let facts = events::principal_facts(user_api_key_dict);
        let key = logged_api_key(&facts);
        let call_id = data.get("litellm_call_id").and_then(JsonValue::as_str);
        let token = request_token(data);
        match self.admissions.release_token(token, call_id, key) {
            TokenRelease::Released(released) => Some(released),
            TokenRelease::Finished => None,
            TokenRelease::Unknown => self.lookup_admission_for(data, key),
        }
    }

    async fn settle_post_call(
        &self,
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

fn is_payload_rejection(event: &LoggerEvent) -> bool {
    let text = event.payload.error_str.as_deref().unwrap_or_default();
    let code = event
        .payload
        .error_information
        .as_ref()
        .and_then(|information| information.error_code.as_ref())
        .and_then(|code| code.as_deref());
    text.contains(RATE_LIMIT_REJECTION_MESSAGE) && code == Some("429")
}

#[async_trait]
impl ProxyCallback for LegacyHandler {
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
        _call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        strip_request_token(data);
        let model = data.get("model").and_then(JsonValue::as_str);
        let metadata = data.get("metadata").and_then(JsonValue::as_object);
        let mut request = AdmissionRequest {
            model: model.map(str::to_owned),
            metadata: metadata.cloned().unwrap_or_default(),
        };
        let global_cap = request
            .metadata
            .get("global_max_parallel_requests")
            .and_then(JsonValue::as_i64);
        let facts = events::principal_facts(user_api_key_dict);
        let key = logged_api_key(&facts);
        let admission = &self.admission;
        match admission.pre_call(user_api_key_dict, &mut request).await {
            Ok(()) => {
                let call_id = data.get("litellm_call_id").and_then(JsonValue::as_str);
                let token = self.admissions.admit(call_id, key, global_cap);
                set_request_token(data, &token);
                write_metadata(data, request.metadata);
                Ok(PreCallReturn::Unchanged)
            }
            Err(error) => {
                write_metadata(data, request.metadata);
                Err(admission_error(error))
            }
        }
    }

    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let outcome = self.settle_post_call(user_api_key_dict, response).await;
        self.admissions.finish_success_hook(request_token(data));
        outcome
    }

    async fn post_call_failure(
        &self,
        request_data: &mut JsonMap,
        error: &ProxyHookError,
        user_api_key_dict: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        let Some(released) = self.release_failure(request_data, error, user_api_key_dict) else {
            return Ok(FailureReply::Original);
        };
        let failure = failure_event(released.user_api_key.as_deref(), released.global_cap);
        log_failure_event(&self.admission.handler, self.counters.as_ref(), &failure).await;
        Ok(FailureReply::Original)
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
        let call_id = events::json_text(call.call_details.get("litellm_call_id"));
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
        self.admissions.finish_success_logger(call_id);
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let (user_api_key, global_cap) = events::failure_metadata(&event.litellm_metadata);
        let payload_call_id = event.payload.litellm_call_id.as_deref();
        let call_id = payload_call_id.or(Some(event.payload.id.as_str()));
        let outcome = self.admissions.finish_failure_logger(FailureLoggerQuery {
            call_id,
            user_api_key,
            global_cap,
            payload_call_id_present: payload_call_id.is_some(),
            skip_release: is_payload_rejection(&event),
        });
        if !matches!(outcome, FailureLoggerOutcome::Released) {
            return Ok(());
        }
        let failure = failure_event(user_api_key, global_cap);
        log_failure_event(&self.admission.handler, self.counters.as_ref(), &failure).await;
        Ok(())
    }
}

fn failure_event(
    user_api_key: Option<&str>,
    global_max_parallel_requests: Option<i64>,
) -> FailureEvent<'_> {
    FailureEvent {
        user_api_key,
        global_max_parallel_requests,
        // the released admission already proves admission, so the failure message must not skip the release
        exception: "",
        parent_otel_span: None,
    }
}

fn write_metadata(data: &mut JsonMap, metadata: JsonMap) {
    if !metadata.is_empty() {
        let _replaced = data.insert(String::from("metadata"), JsonValue::Object(metadata));
    }
}

fn admission_error(error: LegacyAdmissionError) -> ProxyHookError {
    if let LegacyAdmissionError::RateLimit(LegacyRateLimitError::Rejected(rejected)) = &error {
        let headers = rate_limit_headers(rejected.headers.as_ref());
        return proxy_error(429, String::from(RATE_LIMIT_REJECTION_MESSAGE), headers);
    }
    proxy_error(500, error.to_string(), BTreeMap::new())
}

fn rate_limit_headers(source: Option<&HeaderMap>) -> BTreeMap<String, String> {
    source
        .into_iter()
        .flat_map(HeaderMap::iter)
        .filter_map(|(name, value)| {
            let text = value.to_str().ok()?;
            Some((name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}
