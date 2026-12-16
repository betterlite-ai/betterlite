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
    LegacyAdmissions, event_token, request_token, set_request_token, strip_request_token,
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
        let call_id = data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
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
        let Err(error) = outcome else {
            let token = self.admissions.admit(call_id.as_deref());
            set_request_token(&mut request.metadata, &token);
            let _replaced = data.insert(
                String::from("metadata"),
                JsonValue::Object(request.metadata),
            );
            return Ok(PreCallReturn::Unchanged);
        };
        if !request.metadata.is_empty() {
            let _replaced = data.insert(
                String::from("metadata"),
                JsonValue::Object(request.metadata),
            );
        }
        Err(admission_error(error))
    }

    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let token = request_token(data).map(str::to_owned);
        let outcome = self.settle_post_call(user_api_key_dict, response).await;
        self.admissions.finish_success_hook(token.as_deref());
        outcome
    }

    async fn post_call_failure(
        &self,
        request_data: &mut JsonMap,
        _original_exception: &ProxyHookError,
        user_api_key_dict: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        let token = request_token(request_data).map(str::to_owned);
        if !self.admissions.finish_failure(token.as_deref()) {
            return Ok(FailureReply::Original);
        }
        let (metadata_key, global_max_parallel_requests) =
            events::request_failure_metadata(request_data);
        let user_api_key = metadata_key.or_else(|| {
            let facts = events::principal_facts(user_api_key_dict);
            logged_api_key(&facts).map(str::to_owned)
        });
        let failure = FailureEvent {
            user_api_key: user_api_key.as_deref(),
            global_max_parallel_requests,
            // the admission token already proves admission, so the failure message must not skip the release
            exception: "",
            parent_otel_span: None,
        };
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
        let call_id = events::text_field(call.call_details.get("litellm_call_id"));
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
        self.admissions.finish_success_logger(call_id.as_deref());
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let token = event_token(&event.litellm_metadata);
        if !self.admissions.finish_failure(token) {
            return Ok(());
        }
        let (user_api_key, global_max_parallel_requests) =
            events::failure_metadata(&event.litellm_metadata);
        let failure = FailureEvent {
            user_api_key,
            global_max_parallel_requests,
            // the admission token already proves admission, so the failure message must not skip the release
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
