use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::from_utf8;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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
use betterlite_core::api::fine_tuning_create::CreateFineTuningJobCall;
use betterlite_core::api::fine_tuning_read::{FineTuningListCall, FineTuningRetrieveCall};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_reporting::safe_proxy_config::ProxyConfigSnapshot;
use secrecy::ExposeSecret as _;
use tower::ServiceExt as _;

use crate::api::fine_tuning_provider_config::FineTuningProviderConfig;
use crate::api::fine_tuning_routes::ports::{
    ResolvedModelExecutor, TuningError, TuningHooks, TuningJob, TuningPage, TuningSdk, TuningState,
};
use crate::api::fine_tuning_routes::routes;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::auth::auth_identity::AuthContext;
use crate::pass_through_logging::vertex_batch_logging::testing::logging_state;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::state::proxy_diagnostics;

pub(super) const VERSION: &str = "1.105.1";
pub(super) const OPENAI_CONFIG: &str =
    r#"[{"custom_llm_provider":"openai","api_base":"https://openai.mock","api_key":"sk-oa"}]"#;
pub(super) const AZURE_CONFIG: &str =
    r#"[{"custom_llm_provider":"azure","api_base":"https://azure.mock","api_key":"sk-az"}]"#;
pub(super) const BOTH_CONFIGS: &str = r#"[{"custom_llm_provider":"openai","api_base":"https://openai.mock","api_key":"sk-oa"},{"custom_llm_provider":"azure","api_base":"https://azure.mock","api_key":"sk-az"}]"#;
pub(super) const CREATE: &str = r#"{"model":"gpt-4o-mini","training_file":"file_train","custom_llm_provider":"openai","hyperparameters":{"n_epochs":2}}"#;
pub(super) const INVALID_REQUEST: &str =
    "Invalid request, No litellm managed file id or custom_llm_provider provided.";
pub(super) const ROUTER_MISSING: &str = "LLM Router not initialized. Ensure models added to proxy.";
pub(super) const ROUTER_MISSING_DETAIL: &str =
    "{'error': 'LLM Router not initialized. Ensure models added to proxy.'}";
pub(super) const RAW_FILE: &str = "Raw provider file ids cannot be used when require_managed_files is enabled in litellm_settings. Use the LiteLLM managed file id returned when the file was created.";
pub(super) const RAW_JOB: &str = "Raw provider fine-tuning job ids cannot be used when require_managed_files is enabled in litellm_settings. Use the LiteLLM managed fine-tuning job id returned when the fine-tuning job was created.";
pub(super) const TARGET_NAMES: &str = "target_model_names on list fine-tuning jobs must be a list of one model name. Example: ['gpt-4o']";
pub(super) const OWNERSHIP_UNAVAILABLE: &str =
    "Managed resource ownership validation is unavailable.";
pub(super) const HIDDEN: &[(&str, &str)] = &[
    ("model_id", "m1"),
    ("cache_key", "cache-1"),
    ("api_base", "https://provider.test/v1"),
];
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
    "status": "queued",
    "trained_tokens": null,
    "training_file": "file-abc",
    "validation_file": null,
    "estimated_finish": null,
    "integrations": null,
    "metadata": null,
    "method": null
}"#;
pub(super) const PAGE: &str = r#"{"object":"list","data":[],"has_more":false}"#;

pub(super) fn locked<Value>(slot: &Mutex<Value>) -> MutexGuard<'_, Value> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn job_named(id: &str, hidden: &[(&str, &str)]) -> TuningJob {
    let mut fields = json_map(JOB);
    fields.insert(String::from("id"), JsonValue::String(id.to_owned()));
    let job = serde_json::from_value(JsonValue::Object(fields)).expect("the fixture job decodes");
    TuningJob {
        job,
        hidden: hidden
            .iter()
            .map(|(key, value)| ((*key).to_owned(), JsonValue::String((*value).to_owned())))
            .collect(),
    }
}

pub(super) fn job(id: &str) -> TuningJob {
    job_named(id, HIDDEN)
}

pub(super) fn json_map(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the fixture is a JSON object")
}

pub(super) fn text(body: &JsonValue, pointer: &str) -> String {
    body.pointer(pointer)
        .and_then(JsonValue::as_str)
        .unwrap_or_else(|| panic!("{pointer} is not text in {body}"))
        .to_owned()
}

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

// the finetune_settings list a case installs
pub(super) fn configured(text: &str) -> Vec<Json> {
    let list: Json = serde_json::from_str(text).expect("the finetune_settings fixture is a list");
    match list {
        Json::List(items) => items,
        other
        @ (Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            panic!("the finetune_settings fixture is not a list: {other:?}")
        }
    }
}

// the failure hook's view of the error it was handed
pub(super) fn error_tag(error: &TuningError) -> String {
    match error {
        TuningError::Http { status, detail } => format!("http {status} {detail}"),
        TuningError::Proxy(exception) => format!(
            "proxy {} {} {} {}",
            exception.message,
            exception.error_type,
            exception.param.as_deref().unwrap_or("null"),
            exception.code
        ),
        TuningError::Raised {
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
        let scripted = locked(&self.failure).clone();
        if let Some(failure) = scripted {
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
pub(super) struct CreateRecord {
    pub model: String,
    pub training_file: String,
    pub hyperparameters: JsonValue,
    pub suffix: Option<String>,
    pub validation_file: Option<String>,
    pub integrations: JsonValue,
    pub seed: Option<i64>,
    pub provider: String,
    pub api_base: Option<String>,
    pub api_key: Option<String>,
    pub is_async: bool,
}

#[derive(Clone)]
pub(super) struct RetrieveRecord {
    pub job_id: String,
    pub provider: Option<String>,
    pub api_base: Option<String>,
    pub api_key: Option<String>,
}

#[derive(Clone)]
pub(super) struct ListRecord {
    pub after: Option<String>,
    pub limit: Option<i64>,
    pub provider: Option<String>,
    pub api_base: Option<String>,
}

type JobReply = Mutex<Option<Result<Option<TuningJob>, TuningError>>>;
type PageReply = Mutex<Option<Result<Option<TuningPage>, TuningError>>>;

fn create_record(call: &CreateFineTuningJobCall) -> CreateRecord {
    CreateRecord {
        model: call.model.clone(),
        training_file: call.training_file.clone(),
        hyperparameters: serde_json::to_value(&call.hyperparameters)
            .expect("the hyperparameters serialize"),
        suffix: call.suffix.clone(),
        validation_file: call.validation_file.clone(),
        integrations: serde_json::to_value(&call.integrations).expect("the integrations serialize"),
        seed: call.seed,
        provider: call.custom_llm_provider.clone(),
        api_base: call.params.api_base.clone(),
        api_key: call
            .params
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        is_async: call.is_async,
    }
}

fn retrieve_record(call: &FineTuningRetrieveCall) -> RetrieveRecord {
    RetrieveRecord {
        job_id: call.fine_tuning_job_id.clone(),
        provider: call.provider.0.as_ref().map(|name| name.0.clone()),
        api_base: call.params.api_base.clone(),
        api_key: call
            .params
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
    }
}

fn list_record(call: &FineTuningListCall) -> ListRecord {
    ListRecord {
        after: call.after.clone(),
        limit: call.limit,
        provider: call.provider.0.as_ref().map(|name| name.0.clone()),
        api_base: call.params.api_base.clone(),
    }
}

#[derive(Default)]
pub(super) struct Sdk {
    create_reply: JobReply,
    retrieve_reply: JobReply,
    list_reply: PageReply,
    create_calls: Mutex<Vec<CreateRecord>>,
    retrieve_calls: Mutex<Vec<RetrieveRecord>>,
    list_calls: Mutex<Vec<ListRecord>>,
}

impl Sdk {
    pub(super) fn replying(job: TuningJob) -> Self {
        let sdk = Self::default();
        *locked(&sdk.create_reply) = Some(Ok(Some(job.clone())));
        *locked(&sdk.retrieve_reply) = Some(Ok(Some(job.clone())));
        *locked(&sdk.list_reply) = Some(Ok(Some(TuningPage {
            page: json_map(PAGE),
            hidden: job.hidden,
        })));
        sdk
    }

    pub(super) fn returning_none() -> Self {
        let sdk = Self::default();
        *locked(&sdk.create_reply) = Some(Ok(None));
        *locked(&sdk.retrieve_reply) = Some(Ok(None));
        *locked(&sdk.list_reply) = Some(Ok(None));
        sdk
    }

    pub(super) fn failing(error: TuningError) -> Self {
        let sdk = Self::default();
        *locked(&sdk.create_reply) = Some(Err(error.clone()));
        *locked(&sdk.retrieve_reply) = Some(Err(error.clone()));
        *locked(&sdk.list_reply) = Some(Err(error));
        sdk
    }

    pub(super) fn create_calls(&self) -> Vec<CreateRecord> {
        locked(&self.create_calls).clone()
    }

    pub(super) fn retrieve_calls(&self) -> Vec<RetrieveRecord> {
        locked(&self.retrieve_calls).clone()
    }

    pub(super) fn list_calls(&self) -> Vec<ListRecord> {
        locked(&self.list_calls).clone()
    }
}

#[async_trait]
impl TuningSdk for Sdk {
    async fn create(
        &self,
        call: &CreateFineTuningJobCall,
    ) -> Result<Option<TuningJob>, TuningError> {
        locked(&self.create_calls).push(create_record(call));
        locked(&self.create_reply)
            .take()
            .expect("the create SDK is scripted once")
    }

    async fn retrieve(
        &self,
        call: &FineTuningRetrieveCall,
    ) -> Result<Option<TuningJob>, TuningError> {
        locked(&self.retrieve_calls).push(retrieve_record(call));
        locked(&self.retrieve_reply)
            .take()
            .expect("the retrieve SDK is scripted once")
    }

    async fn list(&self, call: &FineTuningListCall) -> Result<Option<TuningPage>, TuningError> {
        locked(&self.list_calls).push(list_record(call));
        locked(&self.list_reply)
            .take()
            .expect("the list SDK is scripted once")
    }
}

#[derive(Clone)]
pub(super) struct ExecutorRecord {
    pub operation: &'static str,
    pub data: JsonMap,
    pub unified_id: Option<String>,
    pub after: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Default)]
pub(super) struct Executor {
    create_reply: JobReply,
    retrieve_reply: JobReply,
    list_reply: Mutex<Option<Result<Option<JsonMap>, TuningError>>>,
    calls: Mutex<Vec<ExecutorRecord>>,
}

impl Executor {
    pub(super) fn replying(job: TuningJob) -> Self {
        let executor = Self::default();
        *locked(&executor.create_reply) = Some(Ok(Some(job.clone())));
        *locked(&executor.retrieve_reply) = Some(Ok(Some(job)));
        *locked(&executor.list_reply) = Some(Ok(Some(json_map(PAGE))));
        executor
    }

    pub(super) fn returning_none() -> Self {
        let executor = Self::default();
        *locked(&executor.create_reply) = Some(Ok(None));
        *locked(&executor.retrieve_reply) = Some(Ok(None));
        *locked(&executor.list_reply) = Some(Ok(None));
        executor
    }

    pub(super) fn failing(error: TuningError) -> Self {
        let executor = Self::default();
        *locked(&executor.create_reply) = Some(Err(error.clone()));
        *locked(&executor.retrieve_reply) = Some(Err(error.clone()));
        *locked(&executor.list_reply) = Some(Err(error));
        executor
    }

    pub(super) fn calls(&self) -> Vec<ExecutorRecord> {
        locked(&self.calls).clone()
    }

    fn record(&self, entry: ExecutorRecord) {
        locked(&self.calls).push(entry);
    }
}

#[async_trait]
impl ResolvedModelExecutor for Executor {
    async fn create(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<TuningJob>, TuningError> {
        self.record(ExecutorRecord {
            operation: "create",
            data: data.clone(),
            unified_id: Some(unified_id.to_owned()),
            after: None,
            limit: None,
        });
        locked(&self.create_reply)
            .take()
            .expect("the create executor is scripted once")
    }

    async fn retrieve(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<TuningJob>, TuningError> {
        self.record(ExecutorRecord {
            operation: "retrieve",
            data: data.clone(),
            unified_id: Some(unified_id.to_owned()),
            after: None,
            limit: None,
        });
        locked(&self.retrieve_reply)
            .take()
            .expect("the retrieve executor is scripted once")
    }

    async fn list(
        &self,
        data: &JsonMap,
        after: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Option<JsonMap>, TuningError> {
        self.record(ExecutorRecord {
            operation: "list",
            data: data.clone(),
            unified_id: None,
            after: after.map(str::to_owned),
            limit,
        });
        locked(&self.list_reply)
            .take()
            .expect("the list executor is scripted once")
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

#[derive(Default)]
pub(super) struct Hooks {
    replacement: Mutex<Option<TuningJob>>,
    fail_with: Mutex<Option<TuningError>>,
    write_call_id: Mutex<Option<String>>,
    successes: Mutex<Vec<SuccessRecord>>,
    failures: Mutex<Vec<FailureRecord>>,
    statuses: Mutex<Vec<String>>,
}

impl Hooks {
    pub(super) fn replacing(job: TuningJob) -> Self {
        let hooks = Self::default();
        *locked(&hooks.replacement) = Some(job);
        hooks
    }

    pub(super) fn failing(error: TuningError) -> Self {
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
impl TuningHooks for Hooks {
    async fn success(
        &self,
        data: &mut JsonMap,
        _auth: &UserAPIKeyAuth,
        job: &TuningJob,
    ) -> Result<Option<TuningJob>, TuningError> {
        locked(&self.successes).push(SuccessRecord {
            data: data.clone(),
            job_id: job.job.id.clone(),
            hidden: job.hidden.clone(),
        });
        let write_call_id = locked(&self.write_call_id).clone();
        if let Some(call_id) = write_call_id {
            data.insert(String::from("litellm_call_id"), JsonValue::String(call_id));
        }
        let fail_with = locked(&self.fail_with).take();
        if let Some(error) = fail_with {
            return Err(error);
        }
        Ok(locked(&self.replacement).take())
    }

    async fn failure(&self, data: &JsonMap, _auth: &UserAPIKeyAuth, error: &TuningError) {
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

    pub(super) fn with_optional_config(mut self, config: Option<&str>) -> Self {
        self.config = config.map(configured);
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

pub(super) fn state(setup: Setup) -> Arc<TuningState<TestKey>> {
    let settings = FineTuningSettings {
        finetune_settings: setup.config,
    };
    Arc::new(TuningState {
        pre_call: setup.pre_call,
        sdk: setup.sdk,
        resolved: setup
            .resolved
            .map(|executor| -> Arc<dyn ResolvedModelExecutor> { executor }),
        hooks: setup.hooks,
        providers: Arc::new(FineTuningProviderConfig::new(&settings)),
        managed_files: setup
            .checker
            .map(|checker| -> Arc<dyn ManagedResourceAccessChecker> { checker }),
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

pub(super) fn assert_envelope(reply: &Reply, status: StatusCode, kind: &str, code: &str) {
    assert_eq!(reply.status, status);
    assert_eq!(text(&reply.body, "/error/type"), kind);
    assert_eq!(text(&reply.body, "/error/code"), code);
    null_at(reply, "/error/param");
}

pub(super) fn assert_job_reply(reply: &Reply, id: &str) {
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(text(&reply.body, "/id"), id);
    assert_eq!(text(&reply.body, "/status"), "queued");
}

pub(super) fn assert_litellm_headers(reply: &Reply) {
    assert_eq!(header(reply, "x-litellm-model-id"), "m1");
    assert_eq!(header(reply, "x-litellm-cache-key"), "cache-1");
    assert_eq!(
        header(reply, "x-litellm-model-api-base"),
        "https://provider.test/v1"
    );
    assert_eq!(header(reply, "x-litellm-version"), VERSION);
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
    state: &Arc<TuningState<TestKey>>,
    method: &str,
    uri: &str,
    body: &str,
) -> Reply {
    call_with(state, method, uri, body, Some(&caller())).await
}

pub(super) async fn call_as(
    state: &Arc<TuningState<TestKey>>,
    method: &str,
    uri: &str,
    body: &str,
    caller: Option<&AuthContext>,
) -> Reply {
    call_with(state, method, uri, body, caller).await
}

async fn call_with(
    state: &Arc<TuningState<TestKey>>,
    method: &str,
    uri: &str,
    body: &str,
    caller: Option<&AuthContext>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(TestKey);
    if let Some(context) = caller {
        builder = builder.extension(context.clone());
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
    let parsed_body = serde_json::from_slice(&bytes).unwrap_or_else(|_error| {
        JsonValue::String(from_utf8(&bytes).unwrap_or_default().to_owned())
    });
    Reply {
        status,
        headers: response_headers,
        body: parsed_body,
    }
}
