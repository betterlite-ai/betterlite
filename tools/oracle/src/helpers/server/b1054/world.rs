use std::sync::{Mutex, MutexGuard};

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

use super::input::{Call, ErrorSpec, HookReply, RouterReply, SdkReply};
use super::setup::{default_job, logging_state};

pub(crate) fn locked<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn raised(spec: &ErrorSpec) -> CancelError {
    CancelError::Raised {
        class: "APIError",
        message: spec.message.clone(),
        status: Some(spec.status),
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

// B004's step as a route sees it: the call id it stamps is the only thing the case sets
pub(crate) struct PreCallFake {
    call_id: Option<String>,
}

impl PreCallFake {
    pub(crate) fn new(call_id: Option<String>) -> Self {
        Self { call_id }
    }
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

// litellm.acancel_fine_tuning_job as B1141 would run it: the kwargs the handler built, then the scripted answer
pub(crate) struct SdkFake {
    reply: SdkReply,
    error: ErrorSpec,
    calls: Mutex<Vec<Value>>,
}

impl SdkFake {
    pub(crate) fn new(call: &Call) -> Self {
        Self {
            reply: call.sdk,
            error: call.sdk_error.clone().unwrap_or(ErrorSpec {
                message: String::from("scripted failure"),
                status: 500,
            }),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> Vec<Value> {
        locked(&self.calls).clone()
    }
}

#[async_trait]
impl CancelSdk for SdkFake {
    async fn cancel(&self, call: &FineTuningCancelCall) -> Result<Option<CancelJob>, CancelError> {
        let mut record = JsonMap::new();
        record.insert(String::from("job_id"), json!(call.fine_tuning_job_id));
        record.insert(
            String::from("custom_llm_provider"),
            json!(call.custom_llm_provider),
        );
        record.insert(String::from("api_base"), json!(call.params.api_base));
        record.insert(
            String::from("api_key"),
            json!(
                call.params
                    .api_key
                    .as_ref()
                    .map(|key| key.expose_secret().to_owned())
            ),
        );
        record.insert(String::from("api_version"), json!(call.params.api_version));
        locked(&self.calls).push(Value::Object(record));
        match self.reply {
            SdkReply::Error => Err(raised(&self.error)),
            SdkReply::None => Ok(None),
            SdkReply::Job => Ok(Some(default_job("ft_a", "m1"))),
        }
    }
}

// llm_router.acancel_fine_tuning_job through B004's resolved-model seam
pub(crate) struct ExecutorFake {
    reply: RouterReply,
    calls: Mutex<Vec<Value>>,
}

impl ExecutorFake {
    pub(crate) fn new(reply: RouterReply) -> Self {
        Self {
            reply,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> Vec<Value> {
        locked(&self.calls).clone()
    }
}

#[async_trait]
impl ResolvedModelExecutor for ExecutorFake {
    async fn cancel(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<CancelJob>, CancelError> {
        locked(&self.calls).push(json!({
            "job_id": data.get("fine_tuning_job_id").cloned().unwrap_or(Value::Null),
            "unified_id": unified_id,
        }));
        match self.reply {
            RouterReply::None => Ok(None),
            RouterReply::Absent | RouterReply::Job => Ok(Some(default_job("ft_public", "m2"))),
        }
    }
}

// B8394/B8395's success and failure hooks, scripted by the case
pub(crate) struct HooksFake {
    reply: HookReply,
    error: Option<ErrorSpec>,
    successes: Mutex<Vec<Value>>,
    failures: Mutex<Vec<Value>>,
}

impl HooksFake {
    pub(crate) fn new(call: &Call) -> Self {
        Self {
            reply: call.hook,
            error: call.hook_error.clone(),
            successes: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn successes(&self) -> Vec<Value> {
        locked(&self.successes).clone()
    }

    pub(crate) fn failures(&self) -> Vec<Value> {
        locked(&self.failures).clone()
    }
}

#[async_trait]
impl CancelHooks for HooksFake {
    async fn success(
        &self,
        data: &mut JsonMap,
        _auth: &UserAPIKeyAuth,
        job: &CancelJob,
    ) -> Result<HookOutcome, CancelError> {
        locked(&self.successes).push(json!({
            "data": Value::Object(data.clone()),
            "job_id": job.job.id,
        }));
        if let Some(error) = &self.error {
            return Err(raised(error));
        }
        if matches!(self.reply, HookReply::Job) {
            Ok(HookOutcome::Replaced(default_job("ft_replaced", "m3")))
        } else {
            Ok(HookOutcome::Kept)
        }
    }

    async fn failure(&self, data: &JsonMap, _auth: &UserAPIKeyAuth, _error: &CancelError) {
        locked(&self.failures).push(json!({
            "data": Value::Object(data.clone()),
        }));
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
