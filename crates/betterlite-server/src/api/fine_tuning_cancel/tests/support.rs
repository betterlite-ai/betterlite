use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::api::fine_tuning_provider_config::Settings as FineTuningSettings;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelCall;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::job::FineTuneJob;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use secrecy::ExposeSecret as _;
use tower::ServiceExt as _;

use crate::api::fine_tuning_cancel::ports::{
    CancelError, CancelHooks, CancelJob, CancelSdk, HookOutcome, ResolvedModelExecutor,
};
use crate::api::fine_tuning_cancel::routes;
use crate::api::fine_tuning_cancel::state::CancelState;
use crate::api::fine_tuning_provider_config::FineTuningProviderConfig;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::auth::auth_identity::AuthContext;
use crate::pass_through_logging::vertex_batch_logging::testing::logging_state;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::state::proxy_diagnostics;

pub(super) const VERSION: &str = "1.105.1";
pub(super) const JOB: &str = r#"{
    "id": "ft_a",
    "created_at": 1700000000,
    "error": null,
    "fine_tuned_model": null,
    "finished_at": null,
    "hyperparameters": {"batch_size": null, "learning_rate_multiplier": null, "n_epochs": 3},
    "model": "gpt-4o-mini-2024-07-18",
    "object": "fine_tuning.job",
    "organization_id": "org-1",
    "result_files": [],
    "seed": null,
    "status": "cancelled",
    "trained_tokens": null,
    "training_file": "file-abc",
    "validation_file": null,
    "estimated_finish": null,
    "integrations": null,
    "metadata": null,
    "method": null
}"#;

pub(super) fn locked<Value>(slot: &Mutex<Value>) -> MutexGuard<'_, Value> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the fixture is valid JSON")
}

pub(super) fn json_map(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the fixture is a JSON object")
}

// the finetune_settings list a case installs
pub(super) fn configured(text: &str) -> Vec<Json> {
    match json(text) {
        Json::List(items) => items,
        other => panic!("the finetune_settings fixture is not a list: {other:?}"),
    }
}

pub(super) fn text(body: &JsonValue, pointer: &str) -> String {
    body.pointer(pointer)
        .and_then(JsonValue::as_str)
        .unwrap_or_else(|| panic!("{pointer} is not text in {body}"))
        .to_owned()
}

// the field is present and null, the way openai_exception_handler writes a missing param
pub(super) fn null_at(reply: &Reply, pointer: &str) {
    assert_eq!(
        reply.body.pointer(pointer).cloned(),
        Some(JsonValue::Null),
        "{pointer}"
    );
}

pub(super) fn unified(decoded: &str) -> String {
    URL_SAFE_NO_PAD.encode(decoded)
}

pub(super) fn job(id: &str, hidden: &[(&str, &str)]) -> CancelJob {
    let mut fields = json_map(JOB);
    fields.insert(String::from("id"), JsonValue::String(id.to_owned()));
    let job = serde_json::from_value(JsonValue::Object(fields)).expect("the fixture job decodes");
    CancelJob {
        job,
        hidden: hidden
            .iter()
            .map(|(key, value)| ((*key).to_owned(), JsonValue::String((*value).to_owned())))
            .collect(),
    }
}

pub(super) fn proxy_error(message: &str, status: u16) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: String::from("internal_server_error"),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// the failure hook's view of the exception it was handed
pub(super) fn error_tag(error: &CancelError) -> String {
    match error {
        CancelError::Http { status, detail } => format!("http {status} {detail}"),
        CancelError::Proxy(exception) => format!(
            "proxy {} {} {} {}",
            exception.message,
            exception.error_type,
            exception.param.as_deref().unwrap_or("null"),
            exception.code
        ),
        CancelError::Raised {
            class,
            message,
            status,
        } => format!("raised {class} {status:?} {message}"),
    }
}

pub(super) fn caller() -> AuthContext {
    context(r#"{"api_key":"sk-test"}"#)
}

#[derive(Clone)]
pub(super) struct TestKey;

impl PreCallKey for TestKey {
    fn team_id(&self) -> Option<&str> {
        None
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        None
    }

    fn key_router_settings(&self) -> Option<&JsonValue> {
        None
    }
}

// a caller whose key carries the fields the test names, the way the auth stage hands one to a route
pub(super) fn context(fields: &str) -> AuthContext {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("a key object");
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("a readable key");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .expect("a principal");
    principal.source_key = SourceKey(Some(key));
    AuthContext { principal }
}

#[derive(Clone)]
pub(super) struct PreCallRecord {
    pub data: JsonMap,
    pub route_type: RouteType,
    pub version: Option<String>,
    pub model: Option<String>,
    pub skip_guardrails: bool,
}

pub(super) struct PreCallFake {
    failure: Mutex<Option<PreCallFailure>>,
    call_id: Mutex<Option<String>>,
    calls: Mutex<Vec<PreCallRecord>>,
}

impl Default for PreCallFake {
    fn default() -> Self {
        Self {
            failure: Mutex::new(None),
            call_id: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl PreCallFake {
    // B004's pre-call stamps the call id the status submission later reads
    pub(super) fn with_call_id(call_id: &str) -> Self {
        let fake = Self::default();
        *locked(&fake.call_id) = Some(call_id.to_owned());
        fake
    }

    pub(super) fn failing(failure: PreCallFailure) -> Self {
        let fake = Self::default();
        *locked(&fake.failure) = Some(failure);
        fake
    }

    pub(super) fn calls(&self) -> Vec<PreCallRecord> {
        locked(&self.calls).clone()
    }
}

#[async_trait]
impl PreCall<TestKey> for PreCallFake {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, TestKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        locked(&self.calls).push(PreCallRecord {
            data: input.data.clone(),
            route_type: input.route_type,
            version: input.version.map(str::to_owned),
            model: input.model.map(str::to_owned),
            skip_guardrails: input.skip_guardrails,
        });
        if let Some(failure) = locked(&self.failure).clone() {
            return Err(PreCallError {
                failure,
                data: input.data,
            });
        }
        let mut data = input.data;
        if let Some(call_id) = locked(&self.call_id).as_ref() {
            data.insert(
                String::from("litellm_call_id"),
                JsonValue::String(call_id.clone()),
            );
        }
        Ok(PreCallOutput {
            data,
            logging: logging_state().expect("the fixture logging state builds"),
        })
    }
}

#[derive(Clone)]
pub(super) struct SdkRecord {
    pub job_id: String,
    pub provider: Option<String>,
    pub api_base: Option<String>,
    pub api_key: Option<String>,
    pub api_version: Option<String>,
    pub organization: Option<String>,
    pub request_timeout: Option<f64>,
    pub max_retries: Option<i64>,
    pub async_flag: bool,
    pub extra_headers: Option<Vec<(String, String)>>,
    pub extra_body: Option<Vec<(String, String)>>,
}

fn pairs(entries: Option<&indexmap::IndexMap<String, String>>) -> Option<Vec<(String, String)>> {
    entries.map(|map| {
        map.iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    })
}

pub(super) struct Sdk {
    reply: Mutex<Option<Result<Option<CancelJob>, CancelError>>>,
    calls: Mutex<Vec<SdkRecord>>,
}

impl Sdk {
    pub(super) fn replying(job: CancelJob) -> Self {
        Self::scripted(Ok(Some(job)))
    }

    pub(super) fn returning_none() -> Self {
        Self::scripted(Ok(None))
    }

    pub(super) fn failing(error: CancelError) -> Self {
        Self::scripted(Err(error))
    }

    fn scripted(reply: Result<Option<CancelJob>, CancelError>) -> Self {
        Self {
            reply: Mutex::new(Some(reply)),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<SdkRecord> {
        locked(&self.calls).clone()
    }
}

#[async_trait]
impl CancelSdk for Sdk {
    async fn cancel(&self, call: &FineTuningCancelCall) -> Result<Option<CancelJob>, CancelError> {
        locked(&self.calls).push(SdkRecord {
            job_id: call.fine_tuning_job_id.clone(),
            provider: call.custom_llm_provider.clone(),
            api_base: call.params.api_base.clone(),
            api_key: call
                .params
                .api_key
                .as_ref()
                .map(|key| key.expose_secret().to_owned()),
            api_version: call.params.api_version.clone(),
            organization: call.params.organization.clone(),
            request_timeout: call.params.request_timeout,
            max_retries: call.params.max_retries,
            async_flag: matches!(
                call.acancel_fine_tuning_job.as_ref(),
                Some(Json::Bool(true))
            ),
            extra_headers: pairs(call.extra_headers.as_ref()),
            extra_body: pairs(call.extra_body.as_ref()),
        });
        locked(&self.reply)
            .take()
            .expect("the SDK is called once per fixture")
    }
}

#[derive(Clone)]
pub(super) struct ExecutorRecord {
    pub data: JsonMap,
    pub unified_id: String,
}

pub(super) struct Executor {
    reply: Mutex<Option<Result<Option<CancelJob>, CancelError>>>,
    calls: Mutex<Vec<ExecutorRecord>>,
}

impl Executor {
    pub(super) fn replying(job: CancelJob) -> Self {
        Self {
            reply: Mutex::new(Some(Ok(Some(job)))),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn returning_none() -> Self {
        Self {
            reply: Mutex::new(Some(Ok(None))),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn failing(error: CancelError) -> Self {
        Self {
            reply: Mutex::new(Some(Err(error))),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<ExecutorRecord> {
        locked(&self.calls).clone()
    }
}

#[async_trait]
impl ResolvedModelExecutor for Executor {
    async fn cancel(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<CancelJob>, CancelError> {
        locked(&self.calls).push(ExecutorRecord {
            data: data.clone(),
            unified_id: unified_id.to_owned(),
        });
        locked(&self.reply)
            .take()
            .expect("the executor is called once per fixture")
    }
}

#[derive(Clone)]
pub(super) struct SuccessRecord {
    pub data: JsonMap,
    pub job_id: String,
    pub hidden: JsonMap,
}

#[derive(Clone)]
pub(super) struct FailureRecord {
    pub data: JsonMap,
    pub error: String,
}

pub(super) struct Hooks {
    replacement: Mutex<Option<CancelJob>>,
    fail_with: Mutex<Option<CancelError>>,
    write_call_id: Mutex<Option<String>>,
    successes: Mutex<Vec<SuccessRecord>>,
    failures: Mutex<Vec<FailureRecord>>,
    statuses: Mutex<Vec<String>>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            replacement: Mutex::new(None),
            fail_with: Mutex::new(None),
            write_call_id: Mutex::new(None),
            successes: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
            statuses: Mutex::new(Vec::new()),
        }
    }
}

impl Hooks {
    pub(super) fn replacing(job: CancelJob) -> Self {
        let hooks = Self::default();
        *locked(&hooks.replacement) = Some(job);
        hooks
    }

    pub(super) fn failing(error: CancelError) -> Self {
        let hooks = Self::default();
        *locked(&hooks.fail_with) = Some(error);
        hooks
    }

    pub(super) fn writing_call_id(call_id: &str) -> Self {
        let hooks = Self::default();
        *locked(&hooks.write_call_id) = Some(call_id.to_owned());
        hooks
    }

    pub(super) fn successes(&self) -> Vec<SuccessRecord> {
        locked(&self.successes).clone()
    }

    pub(super) fn failures(&self) -> Vec<FailureRecord> {
        locked(&self.failures).clone()
    }

    pub(super) fn statuses(&self) -> Vec<String> {
        locked(&self.statuses).clone()
    }
}

#[async_trait]
impl CancelHooks for Hooks {
    async fn success(
        &self,
        data: &mut JsonMap,
        _auth: &UserAPIKeyAuth,
        job: &CancelJob,
    ) -> Result<HookOutcome, CancelError> {
        locked(&self.successes).push(SuccessRecord {
            data: data.clone(),
            job_id: job.job.id.clone(),
            hidden: job.hidden.clone(),
        });
        if let Some(call_id) = locked(&self.write_call_id).clone() {
            data.insert(String::from("litellm_call_id"), JsonValue::String(call_id));
        }
        if let Some(error) = locked(&self.fail_with).take() {
            return Err(error);
        }
        match locked(&self.replacement).take() {
            Some(replacement) => Ok(HookOutcome::Replaced(replacement)),
            None => Ok(HookOutcome::Kept),
        }
    }

    async fn failure(&self, data: &JsonMap, _auth: &UserAPIKeyAuth, error: &CancelError) {
        locked(&self.failures).push(FailureRecord {
            data: data.clone(),
            error: error_tag(error),
        });
    }

    fn success_status(&self, call_id: &str) {
        locked(&self.statuses).push(call_id.to_owned());
    }
}

pub(super) struct Checker {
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

pub(super) struct Setup {
    pub pre_call: Arc<PreCallFake>,
    pub sdk: Arc<Sdk>,
    pub resolved: Option<Arc<Executor>>,
    pub hooks: Arc<Hooks>,
    pub checker: Option<Arc<Checker>>,
    pub require_managed_files: bool,
    // None leaves finetune_settings unset, the way an installation without the key starts
    pub config: Option<Vec<Json>>,
}

impl Setup {
    pub(super) fn new(sdk: Arc<Sdk>) -> Self {
        Self {
            pre_call: Arc::new(PreCallFake::default()),
            sdk,
            resolved: None,
            hooks: Arc::new(Hooks::default()),
            checker: None,
            require_managed_files: false,
            config: Some(Vec::new()),
        }
    }

    pub(super) fn with_pre_call(mut self, pre_call: Arc<PreCallFake>) -> Self {
        self.pre_call = pre_call;
        self
    }

    pub(super) fn with_hooks(mut self, hooks: Arc<Hooks>) -> Self {
        self.hooks = hooks;
        self
    }

    pub(super) fn with_config(mut self, config: &str) -> Self {
        self.config = Some(configured(config));
        self
    }

    pub(super) fn without_config(mut self) -> Self {
        self.config = None;
        self
    }

    pub(super) fn with_checker(mut self, checker: Arc<Checker>, require: bool) -> Self {
        self.checker = Some(checker);
        self.require_managed_files = require;
        self
    }

    pub(super) fn requiring_managed_files(mut self) -> Self {
        self.require_managed_files = true;
        self
    }

    pub(super) fn with_executor(mut self, executor: Arc<Executor>) -> Self {
        self.resolved = Some(executor);
        self
    }
}

pub(super) fn state(setup: Setup) -> Arc<CancelState<TestKey>> {
    let settings = FineTuningSettings {
        finetune_settings: setup.config,
    };
    Arc::new(CancelState {
        pre_call: setup.pre_call,
        sdk: setup.sdk,
        resolved: setup
            .resolved
            .map(|executor| executor as Arc<dyn ResolvedModelExecutor>),
        hooks: setup.hooks,
        providers: Arc::new(FineTuningProviderConfig::new(&settings)),
        managed_files: setup
            .checker
            .map(|checker| checker as Arc<dyn ManagedResourceAccessChecker>),
        require_managed_files: setup.require_managed_files,
        proxy_diagnostics: Arc::new(proxy_diagnostics::Slot {
            notices: Arc::new(BugReportNotices {
                enabled: false,
                snapshot: ProxyConfigSnapshot::default(),
                dockerenv: PathBuf::new(),
            }),
        }),
        request_body: RequestBodySettings::default(),
        limits: ApiLimits::default(),
        detailed_timing: DetailedTiming::default(),
        version: String::from(VERSION),
    })
}

pub(super) struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: JsonValue,
}

pub(super) fn header(reply: &Reply, name: &str) -> String {
    reply
        .headers
        .get(name)
        .unwrap_or_else(|| panic!("the response carries no {name} header"))
        .to_str()
        .expect("the header is text")
        .to_owned()
}

pub(super) async fn call(
    state: &Arc<CancelState<TestKey>>,
    uri: &str,
    body: &str,
    caller: &AuthContext,
) -> Reply {
    call_with(state, uri, body, Some(caller), &[]).await
}

pub(super) async fn call_with(
    state: &Arc<CancelState<TestKey>>,
    uri: &str,
    body: &str,
    caller: Option<&AuthContext>,
    headers: &[(&str, &str)],
) -> Reply {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .extension(TestKey);
    if let Some(context) = caller {
        builder = builder.extension(context.clone());
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    let response = routes(Arc::clone(state))
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let response_headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_error| JsonValue::String(String::from_utf8_lossy(&bytes).into_owned()));
    Reply {
        status,
        headers: response_headers,
        body,
    }
}
