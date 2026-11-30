use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelCall;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server::api::fine_tuning_cancel::ports::{
    CancelError, CancelHooks, CancelJob, CancelSdk, HookOutcome, ResolvedModelExecutor,
};
use betterlite_server::pre_call::failure::{PreCallError, PreCallFailure, ProxyFailure};
use betterlite_server::pre_call::key::PreCallKey;
use betterlite_server::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::input::{ErrorSpec, HookReply, RouterReply, SdkReply};
use super::setup::{default_job, logging_state};

#[derive(Default)]
pub(crate) struct Calls(Mutex<Vec<Value>>);

impl Calls {
    pub(crate) fn push(&self, value: Value) {
        let mut calls = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        calls.push(value);
    }

    pub(crate) fn first(&self) -> Value {
        let calls = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        calls.first().cloned().unwrap_or(Value::Null)
    }
}

fn raised(spec: &ErrorSpec) -> CancelError {
    CancelError::Raised {
        class: "APIError",
        message: spec.message.clone(),
        status: Some(spec.status),
    }
}

fn executor_job(reply: RouterReply) -> Option<CancelJob> {
    match reply {
        RouterReply::None => None,
        RouterReply::Absent | RouterReply::Job => Some(default_job("ft_public", "m2")),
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
    pub call_id: Option<String>,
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
                failure: PreCallFailure::Proxy(ProxyFailure {
                    message: error.message,
                    error_type: String::from("InternalServerError"),
                    param: None,
                    code: 500,
                }),
                data,
            }),
        }
    }
}

pub(crate) struct SdkFake {
    pub reply: SdkReply,
    pub error: ErrorSpec,
    pub calls: Calls,
}

#[async_trait]
impl CancelSdk for SdkFake {
    async fn cancel(&self, call: &FineTuningCancelCall) -> Result<Option<CancelJob>, CancelError> {
        self.calls.push(json!({
            "job_id": call.fine_tuning_job_id,
            "custom_llm_provider": call.custom_llm_provider,
            "api_base": call.params.api_base,
            "api_key": call.params.api_key.as_ref().map(|key| key.expose_secret()),
            "api_version": call.params.api_version,
        }));
        match self.reply {
            SdkReply::Error => Err(raised(&self.error)),
            SdkReply::None => Ok(None),
            SdkReply::Job => Ok(Some(default_job("ft_a", "m1"))),
        }
    }
}

pub(crate) struct ExecutorFake {
    pub reply: RouterReply,
    pub calls: Calls,
}

impl ExecutorFake {
    fn record(&self, data: &JsonMap, unified_id: &str) {
        self.calls.push(json!({
            "job_id": data.get("fine_tuning_job_id").cloned().unwrap_or(Value::Null),
            "unified_id": unified_id,
        }));
    }
}

#[async_trait]
impl ResolvedModelExecutor for ExecutorFake {
    async fn cancel(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<CancelJob>, CancelError> {
        self.record(data, unified_id);
        Ok(executor_job(self.reply))
    }
}

pub(crate) struct HooksFake {
    pub reply: HookReply,
    pub error: Option<ErrorSpec>,
    pub successes: Calls,
    pub failures: Calls,
}

#[async_trait]
impl CancelHooks for HooksFake {
    async fn success(
        &self,
        data: &mut JsonMap,
        _auth: &UserAPIKeyAuth,
        job: &CancelJob,
    ) -> Result<HookOutcome, CancelError> {
        self.successes.push(json!({
            "data": Value::Object(data.clone()),
            "job_id": job.job.id,
        }));
        if let Some(error) = &self.error {
            return Err(raised(error));
        }
        if matches!(self.reply, HookReply::Job) {
            return Ok(HookOutcome::Replaced(default_job("ft_replaced", "m3")));
        }
        Ok(HookOutcome::Kept)
    }

    async fn failure(&self, data: &JsonMap, _auth: &UserAPIKeyAuth, _error: &CancelError) {
        self.failures
            .push(json!({ "data": Value::Object(data.clone()) }));
    }

    fn success_status(&self, _call_id: &str) {}
}

pub(crate) struct Checker {
    pub allow: bool,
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
