use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelCall;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server::api::fine_tuning_cancel::ports::{
    CancelError, CancelHooks, CancelJob, CancelSdk, ResolvedModelExecutor,
};
use betterlite_server_management::pre_call::failure::{PreCallError, PreCallFailure};
use betterlite_server_management::pre_call::key::PreCallKey;
use betterlite_server_management::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::input::{ErrorSpec, HookReply, RouterReply, SdkReply};
use super::setup::{default_job, logging_state};

pub(crate) type Calls = Mutex<Vec<Value>>;

fn raised(spec: &ErrorSpec) -> CancelError {
    CancelError::Raised {
        class: "APIError",
        message: spec.message.clone(),
        status: Some(spec.status),
    }
}

fn helper_failure(error: HelperError) -> CancelError {
    CancelError::Raised {
        class: "Internal",
        message: error.message,
        status: None,
    }
}

fn executor_job(reply: RouterReply) -> Result<Option<CancelJob>, Box<HelperError>> {
    match reply {
        RouterReply::None => Ok(None),
        RouterReply::Absent | RouterReply::Job => Ok(Some(default_job("ft_public", "m2")?)),
    }
}

#[derive(Clone)]
pub(crate) struct TestKey;

impl PreCallKey for TestKey {
    fn team_id(&self) -> Option<&str> {
        None
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        None
    }

    fn key_router_settings(&self) -> Option<&Value> {
        None
    }
}

pub(crate) struct PreCallFake {
    pub(crate) call_id: Option<String>,
}

#[async_trait]
impl PreCall<TestKey> for PreCallFake {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, TestKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        let mut data = input.data;
        if let Some(call_id) = &self.call_id {
            data.insert(
                String::from("litellm_call_id"),
                Value::String(call_id.clone()),
            );
        }
        match logging_state() {
            Ok(logging) => Ok(PreCallOutput { data, logging }),
            Err(error) => Err(PreCallError {
                failure: PreCallFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
                    message: error.message,
                    error_type: String::from("InternalServerError"),
                    param: None,
                    code: ExceptionCode::Status(500),
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                }))),
                data,
            }),
        }
    }
}

pub(crate) struct SdkFake {
    pub(crate) reply: SdkReply,
    pub(crate) error: ErrorSpec,
    pub(crate) calls: Calls,
}

#[derive(Clone, Copy)]
enum RecordedCall<'call> {
    Sdk(&'call FineTuningCancelCall),
    Executor {
        data: &'call JsonMap,
        unified_id: &'call str,
    },
}

fn record(calls: &Calls, entry: RecordedCall<'_>) {
    match entry {
        RecordedCall::Sdk(call) => calls.lock().unwrap_or_else(PoisonError::into_inner).push(
            json!({
                "job_id": call.fine_tuning_job_id,
                "custom_llm_provider": call.custom_llm_provider,
                "api_base": call.params.api_base,
                "api_key": call.params.api_key.as_ref().map(|key| key.expose_secret().to_owned()),
                "api_version": call.params.api_version,
            }),
        ),
        RecordedCall::Executor { data, unified_id } => calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(json!({
                "job_id": data.get("fine_tuning_job_id").cloned().unwrap_or(Value::Null),
                "unified_id": unified_id,
            })),
    }
}

#[async_trait]
impl CancelSdk for SdkFake {
    async fn cancel(&self, call: &FineTuningCancelCall) -> Result<Option<CancelJob>, CancelError> {
        record(&self.calls, RecordedCall::Sdk(call));
        match self.reply {
            SdkReply::Error => Err(raised(&self.error)),
            SdkReply::None => Ok(None),
            SdkReply::Job => Ok(Some(
                default_job("ft_a", "m1").map_err(|error| helper_failure(*error))?,
            )),
        }
    }
}

pub(crate) struct ExecutorFake {
    pub(crate) reply: RouterReply,
    pub(crate) calls: Calls,
}

#[async_trait]
impl ResolvedModelExecutor for ExecutorFake {
    async fn cancel(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<CancelJob>, CancelError> {
        record(&self.calls, RecordedCall::Executor { data, unified_id });
        executor_job(self.reply).map_err(|error| helper_failure(*error))
    }
}

pub(crate) struct HooksFake {
    pub(crate) reply: HookReply,
    pub(crate) error: Option<ErrorSpec>,
    pub(crate) successes: Calls,
    pub(crate) failures: Calls,
}

#[async_trait]
impl CancelHooks for HooksFake {
    async fn success(
        &self,
        data: &mut JsonMap,
        _auth: &UserAPIKeyAuth,
        job: &CancelJob,
    ) -> Result<Option<CancelJob>, CancelError> {
        self.successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(json!({
                "data": Value::Object(data.clone()),
                "job_id": job.job.id,
            }));
        if let Some(error) = &self.error {
            return Err(raised(error));
        }
        if matches!(self.reply, HookReply::Job) {
            return Ok(Some(
                default_job("ft_replaced", "m3").map_err(|error| helper_failure(*error))?,
            ));
        }
        Ok(None)
    }

    async fn failure(&self, data: &JsonMap, _auth: &UserAPIKeyAuth, _error: &CancelError) {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(json!({ "data": Value::Object(data.clone()) }));
    }

    fn success_status(&self, _call_id: &str) {}
}

pub(crate) struct Checker {
    pub(crate) allow: bool,
}

#[async_trait]
impl ManagedResourceAccessChecker for Checker {
    async fn can_call_unified_file_id(
        &self,
        _unified_file_id: &str,
        _principal: &Principal,
    ) -> bool {
        self.allow
    }

    async fn can_call_unified_object_id(
        &self,
        _unified_object_id: &str,
        _principal: &Principal,
    ) -> bool {
        self.allow
    }
}
