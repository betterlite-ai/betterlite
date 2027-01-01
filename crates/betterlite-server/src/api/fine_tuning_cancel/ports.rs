use std::collections::BTreeMap;
use std::panic::Location;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelCall;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::job::FineTuneJob;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::fine_tuning_provider_config::FineTuningProviderConfig;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::api::proxy_endpoint_support::{CaughtException, FailureFacts, HttpFailure};
use crate::pre_call::step_port::PreCall;
use crate::state::proxy_diagnostics;

const STRINGIFIED_NONE: &str = "None";

pub struct CancelState<K> {
    pub pre_call: Arc<dyn PreCall<K>>,
    pub sdk: Arc<dyn CancelSdk>,
    pub resolved: Option<Arc<dyn ResolvedModelExecutor>>,
    pub hooks: Arc<dyn CancelHooks>,
    pub providers: Arc<FineTuningProviderConfig>,
    pub managed_files: Option<Arc<dyn ManagedResourceAccessChecker>>,
    pub require_managed_files: bool,
    pub proxy_diagnostics: Arc<proxy_diagnostics::Slot>,
    pub request_body: Settings,
    pub limits: ApiLimits,
    pub detailed_timing: DetailedTiming,
    pub version: String,
}

pub struct CancelJob {
    pub job: FineTuneJob,
    pub hidden: JsonMap,
}

pub enum CancelError {
    Http {
        status: u16,
        detail: String,
    },
    // boxed to keep the error under result_large_err's 128-byte limit
    Proxy(Box<ProxyException>),
    Raised {
        class: &'static str,
        message: String,
        status: Option<u16>,
    },
}

#[async_trait]
pub trait CancelSdk: Send + Sync {
    async fn cancel(&self, call: &FineTuningCancelCall) -> Result<Option<CancelJob>, CancelError>;
}

#[async_trait]
pub trait ResolvedModelExecutor: Send + Sync {
    async fn cancel(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<CancelJob>, CancelError>;
}

#[async_trait]
pub trait CancelHooks: Send + Sync {
    // Some replaces the job the SDK answered with the hook's return value, None keeps it
    async fn success(
        &self,
        data: &mut JsonMap,
        auth: &UserAPIKeyAuth,
        job: &CancelJob,
    ) -> Result<Option<CancelJob>, CancelError>;

    async fn failure(&self, data: &JsonMap, auth: &UserAPIKeyAuth, error: &CancelError);

    fn success_status(&self, call_id: &str);
}

// a raise the two fine-tuning routes share, such as a success hook's, keeps its variant
impl From<TuningError> for CancelError {
    fn from(error: TuningError) -> Self {
        match error {
            TuningError::Http { status, detail } => Self::Http { status, detail },
            TuningError::Proxy(exception) => Self::Proxy(exception),
            TuningError::Raised {
                class,
                message,
                status,
            } => Self::Raised {
                class,
                message,
                status,
            },
        }
    }
}

pub fn cancel_call(data: &JsonMap) -> Result<FineTuningCancelCall, CancelError> {
    let mut fields = JsonMap::new();
    let mut params = JsonMap::new();
    for (key, value) in data {
        match key.as_str() {
            "fine_tuning_job_id" | "custom_llm_provider" | "extra_headers" | "extra_body" => {
                fields.insert(key.clone(), value.clone());
            }
            "api_base" | "api_key" | "api_version" | "organization" | "timeout"
            | "request_timeout" | "max_retries" | "azure_ad_token" => {
                params.insert(key.clone(), value.clone());
            }
            _none => {}
        }
    }
    if !params.is_empty() {
        fields.insert(String::from("params"), JsonValue::Object(params));
    }
    let mut call: FineTuningCancelCall = serde_json::from_value(JsonValue::Object(fields))
        .map_err(|error| CancelError::Raised {
            class: "ValidationError",
            message: error.to_string(),
            status: None,
        })?;
    call.acancel_fine_tuning_job = Some(Json::Bool(true));
    Ok(call)
}

pub(super) fn proxy_exception(mut exception: ProxyException) -> ProxyException {
    exception.param = exception.param.filter(|param| param != STRINGIFIED_NONE);
    exception
}

pub(super) fn rate_limited_exception(limited: &ProxyRateLimitError) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: limited.message.clone(),
        error_type: String::from(openai_error_type_for(429_u16)),
        param: None,
        code: ExceptionCode::Status(429),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[must_use]
pub fn caught(error: &CancelError) -> CaughtException<'_> {
    match error {
        CancelError::Http { status, detail } => CaughtException::Http(HttpFailure {
            status_code: *status,
            detail: detail.clone(),
        }),
        CancelError::Proxy(exception) => CaughtException::Proxy(exception.as_ref().clone()),
        CancelError::Raised {
            class,
            message,
            status,
        } => CaughtException::Failure(FailureFacts {
            message: message.as_str(),
            exception_type: class,
            status_code: *status,
            param: None,
            database_error: None,
            location: Location::caller(),
        }),
    }
}
