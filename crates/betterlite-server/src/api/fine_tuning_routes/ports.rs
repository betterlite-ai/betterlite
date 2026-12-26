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
use betterlite_core::api::fine_tuning_create::CreateFineTuningJobCall;
use betterlite_core::api::fine_tuning_read::{FineTuningListCall, FineTuningRetrieveCall};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_openai::fine_tuning::job::FineTuneJob;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::fine_tuning_provider_config::FineTuningProviderConfig;
use crate::api::proxy_endpoint_support::{CaughtException, FailureFacts, HttpFailure};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::step_port::PreCall;
use crate::state::proxy_diagnostics;

const STRINGIFIED_NONE: &str = "None";
const CREATE_FIELDS: [&str; 10] = [
    "model",
    "training_file",
    "hyperparameters",
    "suffix",
    "validation_file",
    "integrations",
    "seed",
    "custom_llm_provider",
    "extra_headers",
    "extra_body",
];
const CREATE_PARAMS: [&str; 11] = [
    "api_base",
    "api_key",
    "api_version",
    "organization",
    "vertex_project",
    "vertex_location",
    "vertex_credentials",
    "trainingType",
    "timeout",
    "request_timeout",
    "max_retries",
];
const READ_FIELDS: [&str; 2] = ["extra_headers", "extra_body"];
const READ_PARAMS: [&str; 7] = [
    "api_base",
    "api_key",
    "api_version",
    "organization",
    "timeout",
    "request_timeout",
    "max_retries",
];

pub struct TuningState<K> {
    pub pre_call: Arc<dyn PreCall<K>>,
    pub sdk: Arc<dyn TuningSdk>,
    pub resolved: Option<Arc<dyn ResolvedModelExecutor>>,
    pub hooks: Arc<dyn TuningHooks>,
    pub providers: Arc<FineTuningProviderConfig>,
    pub managed_files: Option<Arc<dyn ManagedResourceAccessChecker>>,
    pub require_managed_files: bool,
    pub proxy_diagnostics: Arc<proxy_diagnostics::Slot>,
    pub request_body: Settings,
    pub limits: ApiLimits,
    pub detailed_timing: DetailedTiming,
    pub version: String,
}

#[derive(Clone)]
pub struct TuningJob {
    pub job: FineTuneJob,
    pub hidden: JsonMap,
}

#[derive(Clone)]
pub struct TuningPage {
    pub page: JsonMap,
    pub hidden: JsonMap,
}

#[derive(Clone)]
pub enum TuningError {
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
pub trait TuningSdk: Send + Sync {
    async fn create(
        &self,
        call: &CreateFineTuningJobCall,
    ) -> Result<Option<TuningJob>, TuningError>;

    async fn retrieve(
        &self,
        call: &FineTuningRetrieveCall,
    ) -> Result<Option<TuningJob>, TuningError>;

    async fn list(&self, call: &FineTuningListCall) -> Result<Option<TuningPage>, TuningError>;
}

#[async_trait]
pub trait ResolvedModelExecutor: Send + Sync {
    async fn create(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<TuningJob>, TuningError>;

    async fn retrieve(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<TuningJob>, TuningError>;

    async fn list(
        &self,
        data: &JsonMap,
        after: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Option<JsonMap>, TuningError>;
}

#[async_trait]
pub trait TuningHooks: Send + Sync {
    // Some replaces the job the SDK answered with the hook's return value, None keeps it
    async fn success(
        &self,
        data: &mut JsonMap,
        auth: &UserAPIKeyAuth,
        job: &TuningJob,
    ) -> Result<Option<TuningJob>, TuningError>;

    async fn failure(&self, data: &JsonMap, auth: &UserAPIKeyAuth, error: &TuningError);

    fn success_status(&self, call_id: &str);
}

pub fn create_call(data: &JsonMap) -> Result<CreateFineTuningJobCall, TuningError> {
    let mut fields = JsonMap::new();
    for (key, value) in data {
        if CREATE_FIELDS.contains(&key.as_str()) {
            fields.insert(key.clone(), value.clone());
        }
    }
    let params = params_map(data, &CREATE_PARAMS);
    if !params.is_empty() {
        fields.insert(String::from("params"), JsonValue::Object(params));
    }
    let mut call: CreateFineTuningJobCall = serde_json::from_value(JsonValue::Object(fields))
        .map_err(|error| validation_error(&error))?;
    call.is_async = true;
    Ok(call)
}

pub fn retrieve_call(data: &JsonMap) -> Result<FineTuningRetrieveCall, TuningError> {
    let mut fields = read_fields(data);
    if let Some(job_id) = data.get("fine_tuning_job_id") {
        fields.insert(String::from("fine_tuning_job_id"), job_id.clone());
    }
    serde_json::from_value(JsonValue::Object(fields)).map_err(|error| validation_error(&error))
}

pub fn list_call(
    data: &JsonMap,
    after: Option<&str>,
    limit: Option<i64>,
) -> Result<FineTuningListCall, TuningError> {
    let mut fields = read_fields(data);
    if let Some(after_value) = after {
        fields.insert(
            String::from("after"),
            JsonValue::String(after_value.to_owned()),
        );
    }
    if let Some(limit_value) = limit {
        fields.insert(
            String::from("limit"),
            JsonValue::Number(serde_json::Number::from(limit_value)),
        );
    }
    serde_json::from_value(JsonValue::Object(fields)).map_err(|error| validation_error(&error))
}

fn read_fields(data: &JsonMap) -> JsonMap {
    let mut fields = JsonMap::new();
    for (key, value) in data {
        if READ_FIELDS.contains(&key.as_str()) || READ_PARAMS.contains(&key.as_str()) {
            fields.insert(key.clone(), value.clone());
        }
    }
    if let Some(provider) = data.get("custom_llm_provider") {
        fields.insert(String::from("provider"), provider.clone());
    }
    fields
}

fn params_map(data: &JsonMap, names: &[&str]) -> JsonMap {
    let mut params = JsonMap::new();
    for (key, value) in data {
        if names.contains(&key.as_str()) {
            params.insert(key.clone(), value.clone());
        }
    }
    params
}

// post_call_success_hook's raises: a ProxyException or HTTPException as raised, anything else a bare Exception with no status
#[must_use]
pub fn hook_error(error: ProxyHookError) -> TuningError {
    let (status, detail) = match error {
        ProxyHookError::Proxy(exception) => return TuningError::Proxy(exception),
        ProxyHookError::Http { status, detail } => (status, detail),
        ProxyHookError::GuardrailRaised {
            status, message, ..
        } => (status, message),
        other @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_)) => {
            return TuningError::Raised {
                class: "Exception",
                message: other.to_string(),
                status: None,
            };
        }
    };
    TuningError::Http { status, detail }
}

fn validation_error(error: &serde_json::Error) -> TuningError {
    TuningError::Raised {
        class: "ValidationError",
        message: error.to_string(),
        status: None,
    }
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
pub fn caught(error: &TuningError) -> CaughtException<'_> {
    match error {
        TuningError::Http { status, detail } => CaughtException::Http(HttpFailure {
            status_code: *status,
            detail: detail.clone(),
        }),
        TuningError::Proxy(exception) => CaughtException::Proxy(exception.as_ref().clone()),
        TuningError::Raised {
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
