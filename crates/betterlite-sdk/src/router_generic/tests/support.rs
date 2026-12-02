use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::passthrough_call::{PassthroughBody, PassthroughReply};
use betterlite_error::error::ErrorClass;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset};
use tokio::runtime::Handle;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::ports::WrapperClock;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use crate::router_completion::ports::{
    Compaction, DeploymentClients, ErrorStamps, FallbackRuns, FallbackStreamHelpers,
    PromptManagement, ReasoningSteps, RouterMetrics, Routing, Schedulers, StreamWrappers,
};
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, CallCounts, Deployment, DeploymentSlot, FallbackRun, PreparedHidden,
    RouterError, RouterService, RouterStream, Selection, StreamTakeover, SyncAnswer, SyncAttempt,
    SyncBridge,
};
use crate::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use crate::silent_experiment::SilentExperiments;

use crate::router_generic::ports::{
    EndpointModels, FallbackControls, GenericAttempt, GenericDeployments, GenericFallbacks,
    GenericProviders, MessagesAttempt, MessagesCall, MessagesCallAnswer, MessagesEntry,
    MessagesEntryCall, MessagesStreamSource, RefusalChecks,
};
use crate::router_generic::{RouterGeneric, RouterGenericParts};

pub(super) const VIDEO: &str = "video_generation";
pub(super) const GROUP: &str = "my-group";
pub(super) const DEPLOYMENT_MODEL: &str = "dep-deepseek";

pub(super) fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn json(source: &str) -> Json {
    serde_json::from_str(source).expect("the fixture is JSON")
}

pub(super) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(super) fn object(pairs: &[(&str, Json)]) -> JsonObject {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

pub(super) fn request(pairs: &[(&str, Json)]) -> RequestMap {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

pub(super) fn counts(router: &RouterCompletion, model: &str) -> CallCounts {
    lock(&router.counters)
        .get(model)
        .copied()
        .unwrap_or_default()
}

pub(super) fn settings() -> RouterSettings {
    RouterSettings {
        cache_responses: true,
        default_priority: None,
        default_litellm_params: JsonObject::new(),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        expose_router_debug_in_errors: false,
    }
}

pub(super) fn deployment() -> Deployment {
    let litellm_params = object(&[
        ("model", text(DEPLOYMENT_MODEL)),
        ("api_base", text("https://dep.example")),
    ]);
    Deployment {
        model_name: String::from(GROUP),
        litellm_params,
        model_info: object(&[("id", text("dep-1"))]),
    }
}

pub(super) struct FixedClock;

impl WrapperClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2023-11-14T22:13:20+00:00").expect("a fixed timestamp")
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

// The B6020 services a generic call never reaches; a real answer keeps a stray call from panicking.
pub(super) struct Unused;

impl FallbackStreamHelpers for Unused {
    fn partial_usage(&self, _chunks: &[Json]) -> Option<JsonObject> {
        None
    }

    fn combine_usage(
        &self,
        _fallback: &JsonObject,
        _partial: &JsonObject,
    ) -> Result<JsonObject, RouterError> {
        Ok(JsonObject::new())
    }

    fn has_generated_content(&self, _chunks: &[Json]) -> bool {
        false
    }

    fn prepare_hidden(&self, hidden: JsonObject) -> PreparedHidden {
        PreparedHidden {
            hidden,
            headers: AdditionalHeaders::new(),
        }
    }

    fn adopted_hidden(&self, _prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
        None
    }

    fn apply_to_item(&self, _item: &mut Json, _prepared: &PreparedHidden) {}
}

impl StreamWrappers for Unused {
    fn wrap(&self, _takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        Box::new(Unused)
    }
}

#[async_trait]
impl RouterStream for Unused {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(None)
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> JsonObject {
        JsonObject::new()
    }
}

impl ReasoningSteps for Unused {
    fn drop_effort(&self, _deployment: &Deployment, _model: &str, _request: &mut RequestMap) {}

    fn params(&self, _deployment: &Deployment, _request: &RequestMap) -> JsonObject {
        JsonObject::new()
    }
}

#[async_trait]
impl Schedulers for Unused {
    async fn schedule(
        &self,
        _request: RequestMap,
        _priority: i64,
        _call: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from("the scheduler is unused"))
    }
}

impl RouterMetrics for Unused {
    fn service_success(
        &self,
        _service: RouterService,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) {
    }

    fn track_deployment(&self, _deployment: &Deployment) {}
}

#[async_trait]
impl PromptManagement for Unused {
    fn is_prompt_management_model(&self, _model: &str) -> bool {
        false
    }

    async fn factory(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from("prompt management is unused"))
    }
}

#[async_trait]
impl FallbackRuns for Unused {
    fn update(&self, _model: &str, _request: &mut RequestMap) -> Result<(), RouterError> {
        Ok(())
    }

    async fn run(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from("the chat fallback walk is unused"))
    }

    async fn run_sync(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        Err(RouterError::from("the chat fallback walk is unused"))
    }
}

impl SyncBridge for Unused {
    fn block_on(
        &self,
        _future: Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + '_>>,
    ) -> Result<SyncAnswer, RouterError> {
        Err(RouterError::from("the bridge is unused"))
    }
}

#[async_trait]
impl CallTarget for Unused {
    fn name(&self) -> &str {
        "_unused"
    }

    async fn call(
        &self,
        _request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        Ok(CallOutcome::Response(Json::Null))
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

pub(super) struct FakeRouting {
    pub(super) deployment: Deployment,
    pub(super) selection_error: Mutex<Option<RouterError>>,
    pub(super) check_error: Mutex<Option<RouterError>>,
    pub(super) selections: Mutex<Vec<String>>,
    pub(super) specifics: Mutex<Vec<Option<String>>>,
    pub(super) sync_selections: Mutex<Vec<String>>,
    pub(super) checks: Mutex<Vec<String>>,
    pub(super) sync_checks: Mutex<Vec<String>>,
}

impl FakeRouting {
    fn pick(&self) -> Result<Deployment, RouterError> {
        let failure = lock(&self.selection_error).clone();
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(self.deployment.clone())
    }
}

#[async_trait]
impl Routing for FakeRouting {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        lock(&self.selections).push(selection.0.to_owned());
        lock(&self.specifics).push(selection.2.map(str::to_owned));
        self.pick()
    }

    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        lock(&self.sync_selections).push(selection.0.to_owned());
        lock(&self.specifics).push(selection.2.map(str::to_owned));
        self.pick()
    }

    fn model_names_contains(&self, _model: &str) -> bool {
        false
    }

    fn has_model_id(&self, _model: &str) -> bool {
        false
    }

    async fn check(&self, dep: &Deployment, _: &RequestMap) -> Result<(), RouterError> {
        lock(&self.checks).push(dep.model_name.clone());
        lock(&self.check_error).clone().map_or(Ok(()), Err)
    }

    async fn check_sync(&self, dep: &Deployment, _: &RequestMap) -> Result<(), RouterError> {
        lock(&self.sync_checks).push(dep.model_name.clone());
        Ok(())
    }

    fn blocks(&self, _model: &str, _response: &Json, _request: &RequestMap) -> bool {
        false
    }
}

pub(super) struct FakeStamps {
    pub(super) stamped: Mutex<Vec<String>>,
    pub(super) requests: Mutex<Vec<RequestMap>>,
}

impl ErrorStamps for FakeStamps {
    fn stamp(&self, error: &mut RouterError, deployment: &Deployment, request: &RequestMap) {
        lock(&self.stamped).push(deployment.model_name.clone());
        lock(&self.requests).push(request.clone());
        if error.failed_deployment_id.is_some() {
            return;
        }
        if let Some(Json::Text(id)) = deployment.model_info.get("id") {
            error.failed_deployment_id = Some(id.clone());
        }
    }
}

pub(super) struct FakeClients {
    pub(super) give_slot: AtomicBool,
    pub(super) released: Arc<AtomicBool>,
    pub(super) slot_requests: Mutex<Vec<String>>,
}

impl DeploymentClients for FakeClients {
    fn update(
        &self,
        _deployment: &Deployment,
        _request: &mut RequestMap,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    fn sync_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        Json::Null
    }

    fn async_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        Json::Null
    }

    fn slot(
        &self,
        deployment: &Deployment,
        _request: &RequestMap,
    ) -> Option<Box<dyn DeploymentSlot>> {
        if !self.give_slot.load(Ordering::SeqCst) {
            return None;
        }
        lock(&self.slot_requests).push(deployment.model_name.clone());
        Some(Box::new(FakeSlot {
            released: Arc::clone(&self.released),
        }))
    }
}

struct FakeSlot {
    released: Arc<AtomicBool>,
}

impl DeploymentSlot for FakeSlot {
    fn release(self: Box<Self>) {
        self.released.store(true, Ordering::SeqCst);
    }
}

pub(super) struct FakeCompaction {
    pub(super) calls: Mutex<Vec<(String, RequestMap)>>,
    pub(super) fail_with: Mutex<Option<RouterError>>,
}

#[async_trait]
impl Compaction for FakeCompaction {
    async fn compact(
        &self,
        _deployment: &Deployment,
        mut request: RequestMap,
        surface: &str,
    ) -> Result<RequestMap, RouterError> {
        lock(&self.calls).push((surface.to_owned(), request.clone()));
        let failure = lock(&self.fail_with).clone();
        if let Some(error) = failure {
            return Err(error);
        }
        request.insert(String::from("compacted"), Json::Bool(true));
        Ok(request)
    }
}

pub(super) struct FakeGenericFallbacks {
    pub(super) updates: Mutex<Vec<(String, String)>>,
    pub(super) runs: Mutex<Vec<FallbackRun>>,
    pub(super) run_error: Mutex<Option<GenericError>>,
}

#[async_trait]
impl GenericFallbacks for FakeGenericFallbacks {
    fn update(&self, model: &str, _: &mut RequestMap, key: &str) -> Result<(), RouterError> {
        lock(&self.updates).push((model.to_owned(), key.to_owned()));
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        lock(&self.runs).push((*run).clone());
        let failure = lock(&self.run_error).take();
        if let Some(error) = failure {
            return Err(error);
        }
        attempt.call(run.request).await
    }
}

pub(super) struct FakeGenericDeployments {
    pub(super) updates: Mutex<Vec<(String, String)>>,
}

impl GenericDeployments for FakeGenericDeployments {
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        function_name: &str,
    ) -> Result<(), RouterError> {
        lock(&self.updates).push((deployment.model_name.clone(), function_name.to_owned()));
        request.insert(
            String::from("model_info"),
            Json::Object(deployment.model_info.clone()),
        );
        Ok(())
    }
}

pub(super) struct FakeProviders {
    pub(super) provider: Mutex<Option<String>>,
}

impl GenericProviders for FakeProviders {
    fn provider(&self, _litellm_params: &JsonObject) -> Option<String> {
        lock(&self.provider).clone()
    }
}

pub(super) struct FakeEndpoints {
    pub(super) rewrites: Mutex<Vec<(String, String, String)>>,
}

impl EndpointModels for FakeEndpoints {
    fn rewrite(
        &self,
        endpoint: &str,
        model: &str,
        model_name: &str,
        _request: &RequestMap,
    ) -> String {
        lock(&self.rewrites).push((endpoint.to_owned(), model.to_owned(), model_name.to_owned()));
        String::from("/v2/rewritten")
    }
}

pub(super) struct FakeControls {
    pub(super) calls: Mutex<Vec<RequestMap>>,
}

impl FallbackControls for FakeControls {
    fn controls(&self, request: &RequestMap) -> JsonObject {
        lock(&self.calls).push(request.clone());
        object(&[("num_retries", json("2"))])
    }
}

pub(super) struct FakeRefusal {
    pub(super) raises: Mutex<bool>,
    pub(super) calls: Mutex<Vec<(String, String, Json)>>,
}

impl RefusalChecks for FakeRefusal {
    fn raises(
        &self,
        function_name: &str,
        model: &str,
        response: &Json,
        _request: &RequestMap,
    ) -> bool {
        lock(&self.calls).push((function_name.to_owned(), model.to_owned(), response.clone()));
        *lock(&self.raises)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct LiveFacts {
    pub(super) hidden_params: HiddenParams,
    pub(super) has_buffered_provider_output: bool,
    pub(super) chunks: Option<Vec<Json>>,
    pub(super) messages: Option<Vec<Json>>,
    pub(super) model: Option<String>,
}

// The provider's live readers; a test moves its facts while the stream advances.
pub(super) struct FakeStreamSource {
    pub(super) facts: Mutex<LiveFacts>,
}

impl MessagesStreamSource for FakeStreamSource {
    fn hidden_params(&self) -> HiddenParams {
        lock(&self.facts).hidden_params.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        lock(&self.facts).has_buffered_provider_output
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        lock(&self.facts).chunks.clone()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        lock(&self.facts).messages.clone()
    }

    fn model(&self) -> Option<String> {
        lock(&self.facts).model.clone()
    }
}

#[derive(Clone)]
pub(super) enum MessagesAnswer {
    Response(Json),
    Stream(Vec<Vec<u8>>),
    LiveStream {
        chunks: Vec<Vec<u8>>,
        updates: Vec<LiveFacts>,
    },
    LiveError {
        error: MessagesExecuteError,
        updates: Vec<LiveFacts>,
    },
    LivePending {
        updates: Vec<LiveFacts>,
    },
    StreamError(ErrorClass),
    StreamRaised(RaisedException),
    StreamFailure,
    None,
    Error(ErrorClass),
}

pub(super) struct FakeMessages {
    pub(super) answer: Mutex<MessagesAnswer>,
    pub(super) source: Arc<FakeStreamSource>,
    pub(super) stream_error: Mutex<Option<MessagesExecuteError>>,
    pub(super) inputs: Mutex<Vec<MessagesNativeCallInput>>,
}

#[async_trait]
impl MessagesCall for FakeMessages {
    async fn call(&self, input: MessagesNativeCallInput) -> Result<MessagesCallAnswer, ErrorClass> {
        lock(&self.inputs).push(input);
        let answer = lock(&self.answer).clone();
        let result = match answer {
            MessagesAnswer::Response(body) => MessagesEntryResult::Response(body),
            MessagesAnswer::Stream(chunks) => {
                MessagesEntryResult::Stream(Box::new(EntryStream::plain(chunks)))
            }
            MessagesAnswer::LiveStream { chunks, updates } => {
                let items = chunks.into_iter().map(Ok).collect();
                MessagesEntryResult::Stream(Box::new(EntryStream {
                    items,
                    source: Some(Arc::clone(&self.source)),
                    updates: VecDeque::from(updates),
                    pending_after_update: false,
                }))
            }
            MessagesAnswer::LiveError { error, updates } => {
                MessagesEntryResult::Stream(Box::new(EntryStream {
                    items: VecDeque::from([Err(error)]),
                    source: Some(Arc::clone(&self.source)),
                    updates: VecDeque::from(updates),
                    pending_after_update: false,
                }))
            }
            MessagesAnswer::LivePending { updates } => {
                MessagesEntryResult::Stream(Box::new(EntryStream {
                    items: VecDeque::new(),
                    source: Some(Arc::clone(&self.source)),
                    updates: VecDeque::from(updates),
                    pending_after_update: true,
                }))
            }
            MessagesAnswer::StreamError(class) => {
                let items =
                    VecDeque::from([Err(MessagesExecuteError::Classified(Box::new(class)))]);
                MessagesEntryResult::Stream(Box::new(EntryStream::from_items(items)))
            }
            MessagesAnswer::StreamRaised(raised) => {
                let items = VecDeque::from([Err(MessagesExecuteError::Raised(Box::new(raised)))]);
                MessagesEntryResult::Stream(Box::new(EntryStream::from_items(items)))
            }
            MessagesAnswer::StreamFailure => {
                let error = lock(&self.stream_error)
                    .take()
                    .expect("the stream failure is set");
                let items = VecDeque::from([Err(error)]);
                MessagesEntryResult::Stream(Box::new(EntryStream::from_items(items)))
            }
            MessagesAnswer::None => MessagesEntryResult::None,
            MessagesAnswer::Error(class) => return Err(class),
        };
        Ok(MessagesCallAnswer {
            answer: result,
            source: self.source.clone(),
        })
    }
}

struct EntryStream {
    items: VecDeque<Result<Vec<u8>, MessagesExecuteError>>,
    source: Option<Arc<FakeStreamSource>>,
    updates: VecDeque<LiveFacts>,
    pending_after_update: bool,
}

impl EntryStream {
    fn plain(chunks: Vec<Vec<u8>>) -> Self {
        Self {
            items: chunks.into_iter().map(Ok).collect(),
            source: None,
            updates: VecDeque::new(),
            pending_after_update: false,
        }
    }

    fn from_items(items: VecDeque<Result<Vec<u8>, MessagesExecuteError>>) -> Self {
        Self {
            items,
            source: None,
            updates: VecDeque::new(),
            pending_after_update: false,
        }
    }
}

#[async_trait]
impl MessagesExecuteStream for EntryStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        let update = self.updates.pop_front();
        if let (Some(source), Some(facts)) = (self.source.as_ref(), update) {
            *lock(&source.facts) = facts;
        }
        if self.pending_after_update {
            std::future::pending::<()>().await;
        }
        match self.items.pop_front() {
            None => Ok(None),
            Some(Ok(chunk)) => Ok(Some(chunk)),
            Some(Err(error)) => Err(error),
        }
    }
}

pub(super) struct FakeMessagesAttempt {
    pub(super) requests: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl MessagesAttempt for FakeMessagesAttempt {
    async fn attempt(
        &self,
        request: RequestMap,
        plain: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        lock(&self.requests).push(request.clone());
        plain.call(request).await
    }
}

pub(super) struct FakeEntry {
    pub(super) attempt: Arc<FakeMessagesAttempt>,
    pub(super) calls: Mutex<Vec<(String, RequestMap)>>,
}

#[async_trait]
impl MessagesEntry for FakeEntry {
    async fn with_streaming_fallbacks(
        &self,
        call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        lock(&self.calls).push((call.call_type.to_owned(), call.request.clone()));
        let attempt: Arc<dyn MessagesAttempt> = self.attempt.clone();
        call.router
            .generic_call_with_fallbacks(call.call_type, call.executor, Some(attempt), call.request)
            .await
    }
}

#[derive(Clone)]
pub(super) enum ExecutorAnswer {
    Json(Json),
    Http(u16),
    Error(ErrorClass),
}

pub(super) struct FakeExecutor {
    pub(super) answer: Mutex<ExecutorAnswer>,
    pub(super) calls: Mutex<Vec<GenericRequest>>,
}

#[async_trait]
impl GenericCallExecutor for FakeExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        lock(&self.calls).push(request);
        let answer = lock(&self.answer).clone();
        match answer {
            ExecutorAnswer::Json(body) => Ok(GenericOutcome::Json(body)),
            ExecutorAnswer::Http(status) => Ok(GenericOutcome::Http(passthrough_reply(status))),
            ExecutorAnswer::Error(class) => Err(GenericError::from(class)),
        }
    }
}

fn passthrough_reply(status: u16) -> PassthroughReply {
    PassthroughReply {
        status,
        headers: Vec::new(),
        body: PassthroughBody::Full(Box::new(Bytes::from_static(b"relay"))),
    }
}

#[derive(Default)]
pub(super) struct FakeStream {
    pub(super) hidden: HiddenParams,
    pub(super) buffered: bool,
    pub(super) chunks: Option<Vec<Json>>,
    pub(super) messages: Option<Vec<Json>>,
    pub(super) model: Option<String>,
    pub(super) items: VecDeque<Vec<u8>>,
    pub(super) closed: Arc<AtomicBool>,
}

#[async_trait]
impl GenericStream for FakeStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        Ok(self.items.pop_front())
    }

    async fn close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.buffered
    }

    fn chunks(&self) -> Option<&[Json]> {
        self.chunks.as_ref().map(Vec::as_slice)
    }

    fn messages(&self) -> Option<&[Json]> {
        self.messages.as_ref().map(Vec::as_slice)
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
}

pub(super) struct Fakes {
    pub(super) routing: Arc<FakeRouting>,
    pub(super) stamps: Arc<FakeStamps>,
    pub(super) clients: Arc<FakeClients>,
    pub(super) compaction: Arc<FakeCompaction>,
    pub(super) fallbacks: Arc<FakeGenericFallbacks>,
    pub(super) deployments: Arc<FakeGenericDeployments>,
    pub(super) providers: Arc<FakeProviders>,
    pub(super) endpoints: Arc<FakeEndpoints>,
    pub(super) controls: Arc<FakeControls>,
    pub(super) refusal: Arc<FakeRefusal>,
    pub(super) messages: Arc<FakeMessages>,
    pub(super) entry: Arc<FakeEntry>,
    pub(super) attempt: Arc<FakeMessagesAttempt>,
    pub(super) executor: Arc<FakeExecutor>,
}

pub(super) struct Harness {
    pub(super) fakes: Fakes,
    pub(super) completion: RouterCompletion,
    pub(super) router: RouterGeneric,
    pub(super) parts: RouterGenericParts,
}

pub(super) fn harness() -> Harness {
    let fakes = fakes();
    let completion = completion(&fakes);
    let parts = RouterGenericParts {
        completion: completion.clone(),
        fallbacks: fakes.fallbacks.clone(),
        deployments: fakes.deployments.clone(),
        providers: fakes.providers.clone(),
        endpoints: fakes.endpoints.clone(),
        controls: fakes.controls.clone(),
        refusal: fakes.refusal.clone(),
        messages: fakes.messages.clone(),
        entry: fakes.entry.clone(),
    };
    let router = RouterGeneric::new(parts.clone(), executors(&fakes))
        .expect("the executor names are unique");
    Harness {
        fakes,
        completion,
        router,
        parts,
    }
}

fn fakes() -> Fakes {
    let attempt = Arc::new(FakeMessagesAttempt {
        requests: Mutex::new(Vec::new()),
    });
    Fakes {
        routing: Arc::new(FakeRouting {
            deployment: deployment(),
            selection_error: Mutex::new(None),
            check_error: Mutex::new(None),
            selections: Mutex::new(Vec::new()),
            specifics: Mutex::new(Vec::new()),
            sync_selections: Mutex::new(Vec::new()),
            checks: Mutex::new(Vec::new()),
            sync_checks: Mutex::new(Vec::new()),
        }),
        stamps: Arc::new(FakeStamps {
            stamped: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
        }),
        clients: Arc::new(FakeClients {
            give_slot: AtomicBool::new(false),
            released: Arc::new(AtomicBool::new(false)),
            slot_requests: Mutex::new(Vec::new()),
        }),
        compaction: Arc::new(FakeCompaction {
            calls: Mutex::new(Vec::new()),
            fail_with: Mutex::new(None),
        }),
        fallbacks: Arc::new(FakeGenericFallbacks {
            updates: Mutex::new(Vec::new()),
            runs: Mutex::new(Vec::new()),
            run_error: Mutex::new(None),
        }),
        deployments: Arc::new(FakeGenericDeployments {
            updates: Mutex::new(Vec::new()),
        }),
        providers: Arc::new(FakeProviders {
            provider: Mutex::new(Some(String::from("openai"))),
        }),
        endpoints: Arc::new(FakeEndpoints {
            rewrites: Mutex::new(Vec::new()),
        }),
        controls: Arc::new(FakeControls {
            calls: Mutex::new(Vec::new()),
        }),
        refusal: Arc::new(FakeRefusal {
            raises: Mutex::new(false),
            calls: Mutex::new(Vec::new()),
        }),
        messages: Arc::new(FakeMessages {
            answer: Mutex::new(MessagesAnswer::Response(json(
                r#"{"id":"msg_1","type":"message"}"#,
            ))),
            source: Arc::new(FakeStreamSource {
                facts: Mutex::new(LiveFacts::default()),
            }),
            stream_error: Mutex::new(None),
            inputs: Mutex::new(Vec::new()),
        }),
        entry: Arc::new(FakeEntry {
            attempt: Arc::clone(&attempt),
            calls: Mutex::new(Vec::new()),
        }),
        attempt,
        executor: Arc::new(FakeExecutor {
            answer: Mutex::new(ExecutorAnswer::Json(json(r#"{"id":"video-1"}"#))),
            calls: Mutex::new(Vec::new()),
        }),
    }
}

fn completion(fakes: &Fakes) -> RouterCompletion {
    RouterCompletion {
        parts: Arc::new(completion_parts(fakes)),
        settings: Arc::new(settings()),
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    }
}

fn completion_parts(fakes: &Fakes) -> RouterCompletionParts {
    RouterCompletionParts {
        routing: fakes.routing.clone(),
        stamps: fakes.stamps.clone(),
        fallbacks: Arc::new(Unused),
        helpers: Arc::new(Unused),
        streams: Arc::new(Unused),
        reasoning: Arc::new(Unused),
        compaction: fakes.compaction.clone(),
        scheduler: Arc::new(Unused),
        metrics: Arc::new(Unused),
        clients: fakes.clients.clone(),
        prompts: Arc::new(Unused),
        silent: SilentExperiments {
            runtime: Handle::current(),
        },
        clock: Arc::new(FixedClock),
        bridge: Arc::new(Unused),
        async_target: Arc::new(Unused),
        sync_target: Arc::new(Unused),
    }
}

fn executors(fakes: &Fakes) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    let executor: Arc<dyn GenericCallExecutor> = fakes.executor.clone();
    vec![(String::from(VIDEO), executor)]
}
