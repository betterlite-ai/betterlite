use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, pending};
use std::hint::black_box;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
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
    CallCompaction, Compaction, DeploymentClients, ErrorStamps, FallbackRuns,
    FallbackStreamHelpers, PromptManagement, ReasoningSteps, RouterMetrics, Routing, Schedulers,
    StreamWrappers,
};
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, CallCounts, Deployment, DeploymentSlot, FallbackRun, PreparedHidden,
    PromptCalls, RouterError, RouterService, RouterStream, Selection, StreamTakeover, SyncAnswer,
    SyncAttempt, SyncBridge,
};
use crate::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use crate::silent_experiment::SilentExperiments;

use crate::router_generic::ports::{
    AttemptFailure, AttemptSuccess, EndpointModels, FallbackControls, GenericAttempt,
    GenericDeployments, GenericFallbacks, GenericProviders, MessagesAttempt, MessagesCall,
    MessagesCallAnswer, MessagesEntry, MessagesEntryCall, MessagesStreamSource, RefusalChecks,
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

// the video call over these kwargs, from a caller that hands no logging state and no key
pub(super) fn video_call(args: RequestMap) -> GenericRequest {
    GenericRequest {
        call_type: String::from(VIDEO),
        args,
        logging: None,
        caller: None,
    }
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
        Box::new(Self)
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

    async fn factory(
        &self,
        _calls: PromptCalls<'_>,
        _request: RequestMap,
    ) -> Result<AsyncAnswer, RouterError> {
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
    fn name(&self) -> &'static str {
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
    pub(super) sync_checks: Mutex<VecDeque<(String, usize)>>,
    // whether each selection, async or blocking, carried a compaction handle
    pub(super) handles: Mutex<Vec<bool>>,
    // the key each async pick was handed, in pick order
    pub(super) callers: Mutex<Vec<Option<UserAPIKeyAuth>>>,
}

impl FakeRouting {
    fn pick(&self) -> Result<Deployment, RouterError> {
        let failure = lock(&self.selection_error).clone();
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(self.deployment.clone())
    }

    fn async_check_result(&self) -> Result<(), RouterError> {
        let error = lock(&self.check_error).clone();
        error.map_or_else(|| Ok(()), Err)
    }

    fn record_async_check(&self, deployment: &Deployment) -> Result<(), RouterError> {
        lock(&self.checks).push(deployment.model_name.clone());
        self.async_check_result()
    }
}

#[async_trait]
impl Routing for FakeRouting {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        lock(&self.selections).push(selection.0.to_owned());
        lock(&self.specifics).push(selection.2.map(str::to_owned));
        lock(&self.callers).push(selection.4.cloned());
        lock(&self.handles).push(selection.5.is_some());
        // the routing adapter arms the handle a selection carries before it picks
        if let Some(handle) = selection.5 {
            handle
                .arm(selection.0, selection.3, selection.1, selection.4)
                .await?;
        }
        self.pick()
    }

    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        lock(&self.sync_selections).push(selection.0.to_owned());
        lock(&self.specifics).push(selection.2.map(str::to_owned));
        lock(&self.handles).push(selection.5.is_some());
        self.pick()
    }

    fn model_names_contains(&self, _model: &str) -> bool {
        false
    }

    fn has_model_id(&self, _model: &str) -> bool {
        false
    }

    async fn check(
        &self,
        deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        self.record_async_check(deployment)
    }

    async fn check_sync(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<(), RouterError> {
        let request_field_count = request.len();
        lock(&self.sync_checks).push_back((deployment.model_name.clone(), request_field_count));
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
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        if !self.give_slot.load(Ordering::SeqCst) {
            return Ok(None);
        }
        lock(&self.slot_requests).push(deployment.model_name.clone());
        Ok(Some(Box::new(FakeSlot {
            released: Arc::clone(&self.released),
        })))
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
    pub(super) calls: Arc<Mutex<Vec<(String, RequestMap)>>>,
    pub(super) fail_with: Arc<Mutex<Option<RouterError>>>,
    pub(super) log: Arc<CompactionLog>,
}

// A handle's id is its place in begins; armed and compacted name the handle each arm and compaction ran through.
#[derive(Default)]
pub(super) struct CompactionLog {
    pub(super) begins: Mutex<Vec<String>>,
    pub(super) armed: Mutex<Vec<usize>>,
    pub(super) compacted: Mutex<Vec<usize>>,
}

struct FakeCall {
    calls: Arc<Mutex<Vec<(String, RequestMap)>>>,
    fail_with: Arc<Mutex<Option<RouterError>>>,
    surface: String,
    id: usize,
    log: Arc<CompactionLog>,
}

impl Compaction for FakeCompaction {
    fn begin(&self, surface: &str) -> Arc<dyn CallCompaction> {
        let id = lock(&self.log.begins).len();
        lock(&self.log.begins).push(surface.to_owned());
        Arc::new(FakeCall {
            calls: Arc::clone(&self.calls),
            fail_with: Arc::clone(&self.fail_with),
            surface: surface.to_owned(),
            id,
            log: Arc::clone(&self.log),
        })
    }
}

#[async_trait]
impl CallCompaction for FakeCall {
    async fn arm(
        &self,
        _group: &str,
        _request: &RequestMap,
        _messages: &Json,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> Result<(), RouterError> {
        lock(&self.log.armed).push(self.id);
        Ok(())
    }

    fn pending(&self, _request: &RequestMap) -> bool {
        false
    }

    async fn compact(
        &self,
        _deployment: &Deployment,
        mut request: RequestMap,
    ) -> Result<RequestMap, RouterError> {
        lock(&self.log.compacted).push(self.id);
        lock(&self.calls).push((self.surface.clone(), request.clone()));
        let failure = lock(&self.fail_with).clone();
        if let Some(error) = failure {
            return Err(error);
        }
        request.insert(String::from("compacted"), Json::Bool(true));
        Ok(request)
    }
}

pub(super) struct GenericFallbackUpdate {
    pub(super) model: String,
    pub(super) metadata_key: String,
}

// a walk the fake was handed: its run, and its attempt, which a test calls again as the retry or a fallback hop
pub(crate) struct RecordedRun {
    pub(crate) run: FallbackRun,
    pub(crate) attempt: Arc<dyn GenericAttempt>,
}

pub(crate) struct FakeGenericFallbacks {
    pub(super) updates: Mutex<VecDeque<GenericFallbackUpdate>>,
    pub(crate) runs: Mutex<Vec<RecordedRun>>,
    pub(super) run_error: Mutex<Option<GenericError>>,
}

#[async_trait]
impl GenericFallbacks for FakeGenericFallbacks {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        black_box(request);
        lock(&self.updates).push_back(GenericFallbackUpdate {
            model: String::from(model),
            metadata_key: String::from(metadata_key),
        });
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        lock(&self.runs).push(RecordedRun {
            run: (*run).clone(),
            attempt: Arc::clone(&attempt),
        });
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

impl Default for FakeMessages {
    fn default() -> Self {
        Self {
            answer: Mutex::new(MessagesAnswer::Response(json(
                r#"{"id":"msg_1","type":"message"}"#,
            ))),
            source: Arc::new(FakeStreamSource {
                facts: Mutex::new(LiveFacts::default()),
            }),
            stream_error: Mutex::new(None),
            inputs: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl MessagesCall for FakeMessages {
    async fn call(
        &self,
        input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, GenericError> {
        lock(&self.inputs).push(input);
        let answer = lock(&self.answer).clone();
        let result = self.answer_result(answer)?;
        let source = Arc::clone(&self.source);
        Ok(MessagesCallAnswer {
            answer: result,
            source,
        })
    }
}

impl FakeMessages {
    fn answer_result(&self, answer: MessagesAnswer) -> Result<MessagesEntryResult, ErrorClass> {
        Ok(match answer {
            MessagesAnswer::Response(body) => MessagesEntryResult::Response(body),
            MessagesAnswer::Stream(chunks) => {
                MessagesEntryResult::Stream(Box::new(EntryStream::plain(chunks)))
            }
            MessagesAnswer::None => MessagesEntryResult::None,
            MessagesAnswer::Error(class) => return Err(class),
            MessagesAnswer::LiveStream { chunks, updates } => {
                self.live_stream(chunks.into_iter().map(Ok).collect(), updates, false)
            }
            MessagesAnswer::LiveError { updates } => self.live_stream(
                VecDeque::from([Err(MessagesExecuteError::AdvisorNotBuilt)]),
                updates,
                false,
            ),
            MessagesAnswer::LivePending { updates } => {
                self.live_stream(VecDeque::new(), updates, true)
            }
            MessagesAnswer::StreamError(class) => {
                Self::error_stream(MessagesExecuteError::Classified(Box::new(class)))
            }
            MessagesAnswer::StreamRaised(raised) => {
                Self::error_stream(MessagesExecuteError::Raised(Box::new(raised)))
            }
            MessagesAnswer::StreamFailure => {
                let error = lock(&self.stream_error)
                    .take()
                    .expect("the stream failure is set");
                Self::error_stream(error)
            }
        })
    }

    fn live_stream(
        &self,
        items: VecDeque<Result<Vec<u8>, MessagesExecuteError>>,
        updates: Vec<LiveFacts>,
        pending_after_update: bool,
    ) -> MessagesEntryResult {
        MessagesEntryResult::Stream(Box::new(EntryStream {
            items,
            source: Some(Arc::clone(&self.source)),
            updates: VecDeque::from(updates),
            pending_after_update,
        }))
    }

    fn error_stream(error: MessagesExecuteError) -> MessagesEntryResult {
        let items = VecDeque::from([Err(error)]);
        MessagesEntryResult::Stream(Box::new(EntryStream::from_items(items)))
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
            pending::<()>().await;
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
    ) -> Result<AttemptSuccess, AttemptFailure> {
        lock(&self.requests).push(request.clone());
        plain.call_for_retry(request).await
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
        lock(&self.calls).push((call.request.call_type.clone(), call.request.args.clone()));
        let attempt_source = Arc::clone(&self.attempt);
        let attempt: Arc<dyn MessagesAttempt> = attempt_source;
        call.router
            .generic_call_with_fallbacks(call.executor, Some(attempt), call.request)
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

    fn chunks(&self) -> Option<Vec<Json>> {
        self.chunks.clone()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        self.messages.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }
}

pub(crate) struct Fakes {
    pub(super) routing: Arc<FakeRouting>,
    pub(super) stamps: Arc<FakeStamps>,
    pub(super) clients: Arc<FakeClients>,
    pub(super) compaction: Arc<FakeCompaction>,
    pub(crate) fallbacks: Arc<FakeGenericFallbacks>,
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

pub(crate) struct Harness {
    pub(crate) fakes: Fakes,
    pub(super) completion: RouterCompletion,
    pub(crate) router: RouterGeneric,
    pub(super) parts: RouterGenericParts,
}

mod setup;
pub(crate) use setup::harness;
