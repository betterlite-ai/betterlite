use std::collections::BTreeMap;
use std::panic::Location;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelCall;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::fine_tuning::job::FineTuneJob;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::proxy_endpoint_support::{CaughtException, FailureFacts, HttpFailure};
use crate::pre_call::failure::{PreCallFailure, ProxyFailure};

const STRINGIFIED_NONE: &str = "None";
const CALL_FIELDS: [&str; 4] = [
    "fine_tuning_job_id",
    "custom_llm_provider",
    "extra_headers",
    "extra_body",
];
const PARAM_FIELDS: [&str; 8] = [
    "api_base",
    "api_key",
    "api_version",
    "organization",
    "timeout",
    "request_timeout",
    "max_retries",
    "azure_ad_token",
];

// the job a cancellation answered with, and the private _hidden_params the provider path filled
pub struct CancelJob {
    pub job: FineTuneJob,
    pub hidden: JsonMap,
}

// Everything a cancellation raises, in the three shapes handle_exception_on_proxy reads
pub enum CancelError {
    Http {
        status: u16,
        detail: String,
    },
    Proxy(ProxyException),
    // an ordinary Python exception: str(e) and the status_code attribute it may carry
    Raised {
        class: &'static str,
        message: String,
        status: Option<u16>,
    },
}

// litellm.acancel_fine_tuning_job(**data), which B1141 executes over the call the handler builds
#[async_trait]
pub trait CancelSdk: Send + Sync {
    async fn cancel(&self, call: &FineTuningCancelCall) -> Result<Option<CancelJob>, CancelError>;
}

// llm_router.acancel_fine_tuning_job(**data): B004's resolved-model execution, supplied by the wiring
#[async_trait]
pub trait ResolvedModelExecutor: Send + Sync {
    async fn cancel(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<CancelJob>, CancelError>;
}

// proxy_logging_obj.post_call_success_hook keeps a LiteLLMFineTuningJob result and ignores every other type
pub enum HookOutcome {
    Kept,
    Replaced(CancelJob),
}

// B8394/B8395's hooks and status submission, supplied by the wiring
#[async_trait]
pub trait CancelHooks: Send + Sync {
    async fn success(
        &self,
        data: &mut JsonMap,
        auth: &UserAPIKeyAuth,
        job: &CancelJob,
    ) -> Result<HookOutcome, CancelError>;

    async fn failure(&self, data: &JsonMap, auth: &UserAPIKeyAuth, error: &CancelError);

    fn success_status(&self, call_id: &str);
}

// the typed call litellm.acancel_fine_tuning_job receives: known fields only, and the async flag set
#[must_use]
pub fn cancel_call(data: &JsonMap) -> Result<FineTuningCancelCall, CancelError> {
    let mut fields = JsonMap::new();
    for key in CALL_FIELDS {
        if let Some(value) = data.get(key) {
            fields.insert(key.to_owned(), value.clone());
        }
    }
    let mut params = JsonMap::new();
    for key in PARAM_FIELDS {
        if let Some(value) = data.get(key) {
            params.insert(key.to_owned(), value.clone());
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
    call.acancel_fine_tuning_job = Some(JsonValue::Bool(true));
    Ok(call)
}

// B004's failure shapes, translated back into the exception the cancel handler caught
#[must_use]
pub fn pre_call_error(failure: PreCallFailure) -> CancelError {
    match failure {
        PreCallFailure::Proxy(failure) | PreCallFailure::RateLimited(failure) => {
            CancelError::Proxy(proxy_exception(failure))
        }
        PreCallFailure::Http { status, detail } => CancelError::Http {
            status,
            detail: match detail {
                JsonValue::String(text) => text,
                other => other.to_string(),
            },
        },
    }
}

fn proxy_exception(failure: ProxyFailure) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: failure.message,
        error_type: failure.error_type,
        param: failure.param.filter(|param| param != STRINGIFIED_NONE),
        code: ExceptionCode::Status(i64::from(failure.code)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// the CaughtException B2400 reads, with this frame as the failure's location
#[must_use]
pub fn caught(error: &CancelError) -> CaughtException<'_> {
    match error {
        CancelError::Http { status, detail } => CaughtException::Http(HttpFailure {
            status_code: *status,
            detail: detail.clone(),
        }),
        CancelError::Proxy(exception) => CaughtException::Proxy(exception.clone()),
        CancelError::Raised {
            class,
            message,
            status,
        } => CaughtException::Failure(FailureFacts {
            message: message.as_str(),
            exception_type: *class,
            status_code: *status,
            param: None,
            database_error: None,
            location: Location::caller(),
        }),
    }
}
