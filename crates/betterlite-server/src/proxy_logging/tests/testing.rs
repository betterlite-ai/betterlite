use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_core::routes::CallType;
use betterlite_env::EnvError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use tokio_util::task::TaskTracker;

use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::passthrough::EndpointType;
use crate::proxy_logging::ports::{DuringCall, ProxyHooks, RequestStatusWriter, SuccessCall};
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingError, ProxyLoggingParts};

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
    pub during: Vec<CallType>,
    pub successes: usize,
    pub headers: usize,
    pub failures: usize,
    pub prompt_template_installs: usize,
}

#[derive(Default)]
struct Answers {
    during: Option<Result<(), ProxyHookError>>,
    success: Option<Result<JsonValue, ProxyHookError>>,
    headers: Option<BTreeMap<String, String>>,
    failure: Option<HttpException>,
}

#[derive(Default)]
pub struct RecordingProxyHooks {
    calls: Mutex<RecordedCalls>,
    answers: Mutex<Answers>,
}

impl RecordingProxyHooks {
    #[must_use]
    pub fn calls(&self) -> RecordedCalls {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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

    fn lock_calls(&self) -> MutexGuard<'_, RecordedCalls> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_answers(&self) -> MutexGuard<'_, Answers> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record_during(&self, call_type: CallType) -> Result<(), ProxyHookError> {
        self.lock_calls().during.push(call_type);
        let answer = self.lock_answers().during.clone();
        answer.unwrap_or(Ok(()))
    }

    fn record_success(&self, response: JsonValue) -> Result<JsonValue, ProxyHookError> {
        let mut calls = self.lock_calls();
        calls.successes = calls.successes.saturating_add(1);
        let answer = self.lock_answers().success.clone();
        answer.unwrap_or(Ok(response))
    }

    fn record_headers(&self) -> BTreeMap<String, String> {
        let mut calls = self.lock_calls();
        calls.headers = calls.headers.saturating_add(1);
        let answer = self.lock_answers().headers.clone();
        answer.unwrap_or_default()
    }
}

impl ProxyHooks for RecordingProxyHooks {
    fn pre_call_hook<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        data: Option<JsonMap>,
        _call_type: CallType,
        _endpoint_type: EndpointType,
        _callbacks: &'call [Arc<dyn ProxyCallback>],
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.pre_calls = calls.pre_calls.saturating_add(1);
        Box::pin(async move { Ok(data) })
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
        _input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.failures = calls.failures.saturating_add(1);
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
        _data: &'call JsonMap,
        _key: &'call UserAPIKeyAuth,
        _response: &'call JsonValue,
        _request_headers: Option<&'call BTreeMap<String, String>>,
        _capabilities: &'call CallbackCapabilities,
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
    let parts = ProxyLoggingParts::new(environment, client, Arc::clone(&clock), TaskTracker::new());
    let logging = Arc::new(ProxyLogging::new(
        Arc::new(memory_auth_cache(clock)?),
        false,
        parts,
    )?);
    let hooks = Arc::new(RecordingProxyHooks::default());
    let installed_hooks = Arc::clone(&hooks);
    logging.install_hooks_service(installed_hooks);
    let statuses = Arc::new(RecordingStatusWriter::default());
    let installed_statuses = Arc::clone(&statuses);
    logging.install_request_status_writer(installed_statuses);
    Ok(TestProxyLogging {
        logging,
        hooks,
        statuses,
    })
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
