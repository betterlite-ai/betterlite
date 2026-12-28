use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_env::EnvError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_models::source::CatalogStore;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use tokio_util::task::TaskTracker;

use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::ports::{FailureLogging, RequestStatus};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::{GuardrailCallback, HookOverrides, ProxyCallback};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
use crate::proxy_logging::ports::{
    DuringCall, HeadersCall, PreCall, ProxyHooks, RequestStatusWriter, SuccessCall,
};
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingError, ProxyLoggingParts, callbacks};

#[derive(Debug, thiserror::Error)]
pub enum TestingError {
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error(transparent)]
    Cache(#[from] BackendError),
    #[error(transparent)]
    Logging(#[from] ProxyLoggingError),
}

// What a ProxyLogging built for a test recorded, in call order
#[derive(Clone, Debug, Default)]
pub struct RecordedCalls {
    pub pre_calls: usize,
    pub during: Vec<HookCallType>,
    pub successes: usize,
    pub headers: usize,
    pub failures: usize,
    pub prompt_template_installs: usize,
}

#[derive(Default)]
struct Answers {
    pre_call: Option<Result<Option<JsonMap>, ProxyHookError>>,
    during: Option<Result<(), ProxyHookError>>,
    success: Option<Result<JsonValue, ProxyHookError>>,
    headers: Option<BTreeMap<String, String>>,
    failure: Option<HttpException>,
}

// What one failure hook call was handed: the key's request route and the hook's route, which tell a proxy-only error apart, and the raised error
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandedFailure {
    pub request_route: Option<String>,
    pub route: Option<String>,
    pub error: ProxyHookError,
}

#[derive(Default)]
pub struct RecordingProxyHooks {
    calls: Mutex<RecordedCalls>,
    answers: Mutex<Answers>,
    // the logging object each failure hook call was handed, so a test can log on it as the proxy-only branch does
    failure_logging: Mutex<Vec<Arc<dyn FailureLogging>>>,
    handed_failures: Mutex<Vec<HandedFailure>>,
    pre_call_data: Mutex<Vec<Option<JsonMap>>>,
}

impl RecordingProxyHooks {
    #[must_use]
    pub fn calls(&self) -> RecordedCalls {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_pre_call(&self, answer: Result<Option<JsonMap>, ProxyHookError>) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pre_call = Some(answer);
    }

    pub fn set_during(&self, answer: Result<(), ProxyHookError>) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .during = Some(answer);
    }

    pub fn set_success(&self, answer: Result<JsonValue, ProxyHookError>) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .success = Some(answer);
    }

    pub fn set_headers(&self, answer: BTreeMap<String, String>) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .headers = Some(answer);
    }

    pub fn set_failure(&self, answer: Option<HttpException>) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failure = answer;
    }

    #[must_use]
    pub fn pre_call_data(&self) -> Vec<Option<JsonMap>> {
        self.pre_call_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn failure_logging(&self) -> Vec<Arc<dyn FailureLogging>> {
        self.failure_logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn handed_failures(&self) -> Vec<HandedFailure> {
        self.handed_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn lock_calls(&self) -> MutexGuard<'_, RecordedCalls> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_answers(&self) -> MutexGuard<'_, Answers> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record_during(&self, call_type: HookCallType) -> Result<(), ProxyHookError> {
        self.lock_calls().during.push(call_type);
        let answer = self.lock_answers().during.clone();
        answer.unwrap_or(Ok(()))
    }

    fn record_success(&self, response: JsonValue) -> Result<JsonValue, ProxyHookError> {
        let mut calls = self.lock_calls();
        calls.successes = calls.successes.saturating_add(1);
        drop(calls);
        let answer = self.lock_answers().success.clone();
        answer.unwrap_or(Ok(response))
    }

    fn record_headers(&self) -> BTreeMap<String, String> {
        let mut calls = self.lock_calls();
        calls.headers = calls.headers.saturating_add(1);
        drop(calls);
        let answer = self.lock_answers().headers.clone();
        answer.unwrap_or_default()
    }
}

impl ProxyHooks for RecordingProxyHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.pre_calls = calls.pre_calls.saturating_add(1);
        drop(calls);
        self.pre_call_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.data.clone());
        let answer = self.lock_answers().pre_call.clone();
        Box::pin(async move { answer.unwrap_or(Ok(call.data)) })
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(async move { self.record_during(call.call_type) })
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        Box::pin(async move { self.record_success(call.response) })
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        if let Some(logging) = input.logging {
            self.failure_logging
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(logging);
        }
        let handed = HandedFailure {
            request_route: input.key.request_route,
            route: input.route.map(str::to_owned),
            error: input.error.clone(),
        };
        self.handed_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(handed);
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.failures = calls.failures.saturating_add(1);
        drop(calls);
        let answer = self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failure
            .clone();
        Box::pin(async move { answer })
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(async move { self.record_headers() })
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.prompt_template_installs = calls.prompt_template_installs.saturating_add(1);
    }
}

#[derive(Default)]
pub struct RecordingStatusWriter {
    statuses: Mutex<Vec<(String, RequestStatus)>>,
}

impl RecordingStatusWriter {
    #[must_use]
    pub fn statuses(&self) -> Vec<(String, RequestStatus)> {
        self.statuses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RequestStatusWriter for RecordingStatusWriter {
    fn update_request_status<'call>(
        &'call self,
        call_id: &'call str,
        status: RequestStatus,
    ) -> BoxFuture<'call, ()> {
        let mut statuses = self.statuses.lock().unwrap_or_else(PoisonError::into_inner);
        statuses.push((call_id.to_owned(), status));
        drop(statuses);
        Box::pin(async {})
    }
}

// A ProxyLogging whose route hooks record each call and answer what the test set
pub struct TestProxyLogging {
    pub logging: Arc<ProxyLogging>,
    pub hooks: Arc<RecordingProxyHooks>,
    pub statuses: Arc<RecordingStatusWriter>,
}

pub fn proxy_logging() -> Result<TestProxyLogging, TestingError> {
    let policy = Arc::new(ProxyPolicy::resolve(
        &ProxyTrust::default(),
        &BTreeMap::new(),
    )?);
    let client = ProxiedClient::outbound(&policy)?;
    let clock: Clock = Arc::new(|| 1_000.0_f64);
    let environment: Arc<dyn EnvironmentLookup + Send + Sync> =
        Arc::new(BTreeMap::<String, String>::new());
    let parts = ProxyLoggingParts::new(
        environment,
        client,
        Arc::clone(&clock),
        TaskTracker::new(),
        Arc::new(CatalogStore::bundled()),
    );
    let logging = Arc::new(ProxyLogging::new(
        Arc::new(memory_auth_cache(clock)?),
        false,
        parts,
    )?);
    let hooks = Arc::new(RecordingProxyHooks::default());
    let installed_hooks = Arc::clone(&hooks);
    callbacks::install_hooks_service(&logging, installed_hooks);
    let statuses = Arc::new(RecordingStatusWriter::default());
    let installed_statuses = Arc::clone(&statuses);
    callbacks::install_request_status_writer(&logging, installed_statuses);
    Ok(TestProxyLogging {
        logging,
        hooks,
        statuses,
    })
}

pub fn proxy_logging_with_limiter() -> Result<TestProxyLogging, TestingError> {
    let harness = proxy_logging()?;
    let fake = fake_limiter();
    let factory = V3LimiterCallbacks {
        batch_store: fake.batch_store,
        window_size: 60,
    };
    let stashes = Arc::new(RequestStashes::default());
    let set = LimiterHookSet::assemble(&factory, fake.hook, stashes);
    harness.logging.install_limiter(set)?;
    Ok(harness)
}

fn memory_auth_cache(clock: Clock) -> Result<AuthCache<DualCache<LocalMemoryOps>>, BackendError> {
    let ordinary = Arc::new(LocalMemoryOps::new(1024_i64, Arc::clone(&clock))?);
    let key_objects = Arc::new(LocalMemoryOps::new(1024_i64, clock)?);
    Ok(gateway_cache(
        ordinary,
        key_objects,
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(60.0_f64),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
        45.0_f64,
    ))
}

// a proxy callback that overrides nothing and answers to its name, for tests that only place or count callbacks
struct StubCallback {
    name: String,
}

#[async_trait]
impl ProxyCallback for StubCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &str {
        &self.name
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
}

#[must_use]
pub fn stub_callback(name: &str) -> Arc<dyn ProxyCallback> {
    Arc::new(StubCallback {
        name: name.to_owned(),
    })
}
