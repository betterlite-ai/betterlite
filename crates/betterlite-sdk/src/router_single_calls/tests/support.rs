use crate::router_completion::tests::{NoMetadata, TestLookup};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::passthrough_call::{PassthroughBody, PassthroughReply};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset};
use futures_util::future::FutureExt as _;
use tokio::runtime::Handle;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::{CallError, plain_error};
use crate::call_wrapper::ports::WrapperClock;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_call_contract::executors::DuplicateCallType;
use crate::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use crate::router_completion::ports::{
    CallCompaction, Compaction, DeploymentClients, ErrorStamps, FallbackRuns,
    FallbackStreamHelpers, HookStamps, PromptManagement, ReasoningSteps, RouterMetrics, Routing,
    Schedulers, StreamWrappers,
};
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, CallCounts, Deployment, DeploymentSlot, FallbackRun, Picked,
    PreparedHidden, PromptCalls, RetryFailure, RouterError, RouterService, RouterStream, Selection,
    StreamTakeover, SyncAnswer, SyncAttempt, SyncBridge,
};
use crate::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use crate::router_single_calls::RouterSingleCalls;
use crate::router_single_calls::ports::{BlockingFallbacks, PreCallChecks};
use crate::silent_experiment::SilentExperiments;

type SyncReply = Result<SyncAnswer, RouterError>;

pub(crate) fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(crate) fn object(pairs: &[(&str, Json)]) -> JsonObject {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

pub(crate) fn request(pairs: &[(&str, Json)]) -> RequestMap {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

pub(crate) fn message(content: &str) -> Json {
    Json::Object(object(&[
        ("role", text("user")),
        ("content", text(content)),
    ]))
}

pub(crate) fn deployment(group: &str, model: &str) -> Deployment {
    deployment_with(
        group,
        &[
            ("model", text(model)),
            ("api_base", text("https://dep.example")),
        ],
    )
}

pub(crate) fn deployment_with(group: &str, params: &[(&str, Json)]) -> Deployment {
    Deployment {
        model_name: group.to_owned(),
        litellm_params: object(params),
        model_info: object(&[("id", text("dep-1"))]),
    }
}

pub(crate) fn settings() -> RouterSettings {
    RouterSettings::default()
}

pub(crate) fn response_body(answer: AsyncAnswer) -> Json {
    match answer {
        AsyncAnswer::Response(body) => *body,
        AsyncAnswer::Stream(_) => panic!("the fake executor answers with JSON"),
    }
}

pub(crate) fn sync_body(answer: SyncAnswer) -> Json {
    match answer {
        SyncAnswer::Response(body) => *body,
        SyncAnswer::Stream(_) => panic!("the fake executor answers with JSON"),
    }
}

pub(crate) fn executor_failure() -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Argument {
            key: String::from("response_format"),
            expected: "a supported format",
        },
        failed_deployment_id: Some(String::from("dep-failed")),
        retry_skip_deployment_id: None,
        response_headers: None,
    }))
}

#[derive(Clone)]
pub(crate) struct SelectionRecord {
    pub(crate) group: String,
    pub(crate) messages: Json,
    pub(crate) specific: Option<String>,
    pub(crate) request: RequestMap,
    pub(crate) sync: bool,
    pub(crate) caller: Option<UserAPIKeyAuth>,
}

pub(crate) struct FakeRouting {
    pub(crate) deployment: Mutex<Deployment>,
    pub(crate) selection_error: Mutex<Option<RouterError>>,
    pub(crate) selections: Mutex<Vec<SelectionRecord>>,
    // the stamps a pre-routing hook left before the failing selection's route
    pub(crate) selection_pick: Mutex<HookStamps>,
}

// The failure a fake service was given, or nothing to stop the call.
fn take_failure(error: &Mutex<Option<RouterError>>) -> Result<(), RouterError> {
    let failure = lock(error).clone();
    failure.map_or_else(|| Ok(()), Err)
}

impl FakeRouting {
    fn pick(&self) -> Result<Deployment, RouterError> {
        take_failure(&self.selection_error)?;
        let chosen = lock(&self.deployment).clone();
        Ok(chosen)
    }

    fn record(&self, selection: &Selection<'_>, sync: bool) {
        let record = SelectionRecord {
            group: selection.0.to_owned(),
            messages: selection.1.clone(),
            specific: selection.2.map(str::to_owned),
            request: selection.3.clone(),
            sync,
            caller: selection.4.cloned(),
        };
        lock(&self.selections).push(record);
    }
}

#[async_trait]
impl Routing for FakeRouting {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.record(selection, false);
        self.pick()
    }

    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.record(selection, true);
        self.pick()
    }

    async fn select_for_retry(&self, selection: &Selection<'_>) -> Result<Picked, RetryFailure> {
        self.select_editing(selection)
            .await
            .map_err(|error| RetryFailure {
                error: Box::new(error),
                retry_skip_deployment_id: None,
                pre_routing: lock(&self.selection_pick).clone(),
            })
    }

    fn model_names_contains(&self, _model: &str) -> bool {
        false
    }

    fn has_model_id(&self, _model: &str) -> bool {
        false
    }

    async fn check(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    async fn check_sync(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    fn blocks(&self, _model: &str, _response: &Json, _request: &RequestMap) -> bool {
        false
    }
}

pub(crate) struct FakeChecks {
    pub(crate) checked: Mutex<Vec<String>>,
    pub(crate) error: Mutex<Option<RouterError>>,
}

impl PreCallChecks for FakeChecks {
    fn check(&self, deployment: &Deployment, _request: &RequestMap) -> Result<(), RouterError> {
        lock(&self.checked).push(deployment.model_name.clone());
        take_failure(&self.error)
    }
}

pub(crate) struct FakeClients {
    pub(crate) updates: Mutex<Vec<String>>,
    pub(crate) slots: Mutex<Vec<String>>,
    pub(crate) give_slot: AtomicBool,
    pub(crate) released: Arc<AtomicBool>,
    pub(crate) sync_client: Mutex<Json>,
    pub(crate) async_client: Mutex<Json>,
}

impl DeploymentClients for FakeClients {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        lock(&self.updates).push(deployment.model_name.clone());
        let base = deployment
            .litellm_params
            .get("api_base")
            .cloned()
            .unwrap_or(Json::Null);
        request.entry(String::from("api_base")).or_insert(base);
        Ok(())
    }

    fn sync_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        lock(&self.sync_client).clone()
    }

    fn async_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        lock(&self.async_client).clone()
    }

    fn slot(
        &self,
        deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        if !self.give_slot.load(Ordering::SeqCst) {
            return Ok(None);
        }
        lock(&self.slots).push(deployment.model_name.clone());
        let held = FakeSlot {
            released: Arc::clone(&self.released),
        };
        Ok(Some(Box::new(held)))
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

pub(crate) struct FakeFallbacks {
    pub(crate) updated: Mutex<Vec<String>>,
    pub(crate) update_error: Mutex<Option<RouterError>>,
    pub(crate) runs: Mutex<Vec<FallbackRun>>,
    pub(crate) by_model: AtomicBool,
    pub(crate) failing_models: Mutex<BTreeSet<String>>,
    // the attempt each run was handed, so a test can run its retry or fallback hop again
    pub(crate) attempts: Mutex<Vec<Arc<dyn AsyncAttempt>>>,
}

impl FakeFallbacks {
    // Router.abatch_completion's models: one canned answer or error per model group.
    fn model_reply(&self, request: &RequestMap) -> Result<AsyncAnswer, RouterError> {
        let model = model_name(request);
        if lock(&self.failing_models).contains(&model) {
            return Err(RouterError::from("the model is down"));
        }
        let body = object(&[
            ("model", text(&model)),
            ("content", text(&content_of(request))),
        ]);
        Ok(AsyncAnswer::Response(Box::new(Json::Object(body))))
    }
}

fn model_name(request: &RequestMap) -> String {
    if let Some(Json::Text(name)) = request.get("model") {
        return name.clone();
    }
    String::new()
}

fn content_of(request: &RequestMap) -> String {
    let Some(Json::List(items)) = request.get("messages") else {
        return String::new();
    };
    let Some(Json::Object(first)) = items.first() else {
        return String::new();
    };
    if let Some(Json::Text(content)) = first.get("content") {
        return content.clone();
    }
    String::new()
}

#[async_trait]
impl FallbackRuns for FakeFallbacks {
    fn update(&self, model: &str, _request: &mut RequestMap) -> Result<(), RouterError> {
        lock(&self.updated).push(model.to_owned());
        take_failure(&self.update_error)
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        lock(&self.attempts).push(Arc::clone(&attempt));
        lock(&self.runs).push((*run).clone());
        if self.by_model.load(Ordering::SeqCst) {
            return self.model_reply(&run.request);
        }
        attempt.call(run.request).await
    }

    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        attempt.call(run.request).await
    }
}

pub(crate) struct FakeBlocking {
    pub(crate) retries: AtomicI64,
    pub(crate) runs: Mutex<Vec<FallbackRun>>,
}

#[async_trait]
impl BlockingFallbacks for FakeBlocking {
    fn num_retries(&self) -> i64 {
        self.retries.load(Ordering::SeqCst)
    }

    async fn run(&self, run: Box<FallbackRun>, attempt: Arc<dyn SyncAttempt>) -> SyncReply {
        lock(&self.runs).push((*run).clone());
        attempt.call(run.request).await
    }
}

pub(crate) struct FakeScheduler {
    pub(crate) priorities: Mutex<Vec<i64>>,
    pub(crate) requests: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl Schedulers for FakeScheduler {
    async fn schedule(
        &self,
        request: RequestMap,
        priority: i64,
        call: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        lock(&self.priorities).push(priority);
        lock(&self.requests).push(request.clone());
        call.call(request).await
    }
}

pub(crate) enum Reply {
    Json(Json),
    Failure(GenericError),
    Bytes,
    Stream,
    Http,
}

pub(crate) struct FakeExecutor {
    pub(crate) calls: Mutex<Vec<GenericRequest>>,
    pub(crate) reply: Mutex<Option<Reply>>,
    pub(crate) released: Option<Arc<AtomicBool>>,
    pub(crate) released_at_call: Mutex<Vec<bool>>,
}

impl FakeExecutor {
    pub(crate) fn fail_with(&self, error: GenericError) {
        *lock(&self.reply) = Some(Reply::Failure(error));
    }

    pub(crate) fn reply_with(&self, reply: Reply) {
        *lock(&self.reply) = Some(reply);
    }
}

#[async_trait]
impl GenericCallExecutor for FakeExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        lock(&self.calls).push(request);
        if let Some(flag) = &self.released {
            lock(&self.released_at_call).push(flag.load(Ordering::SeqCst));
        }
        let taken = lock(&self.reply).take();
        let reply =
            taken.unwrap_or_else(|| Reply::Json(Json::Object(object(&[("ok", Json::Bool(true))]))));
        match reply {
            Reply::Json(body) => Ok(GenericOutcome::Json(body)),
            Reply::Failure(error) => Err(error),
            Reply::Bytes => Ok(GenericOutcome::Bytes(vec![1_u8, 2_u8])),
            Reply::Stream => Ok(GenericOutcome::Stream(Box::new(EmptyStream))),
            Reply::Http => Ok(GenericOutcome::Http(PassthroughReply {
                status: 200,
                headers: Vec::new(),
                body: PassthroughBody::Full(Box::new(Bytes::from_static(b"{}"))),
            })),
        }
    }
}

struct EmptyStream;

#[async_trait]
impl GenericStream for EmptyStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        Ok(None)
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        None
    }
}

struct StubStamps;

impl ErrorStamps for StubStamps {
    fn stamp(&self, _error: &mut RouterError, _deployment: &Deployment, _request: &RequestMap) {}
}

struct StubHelpers;

impl FallbackStreamHelpers for StubHelpers {
    fn partial_usage(&self, _chunks: &[Json]) -> Option<JsonObject> {
        None
    }

    fn combine_usage(
        &self,
        fallback: &JsonObject,
        _partial: &JsonObject,
    ) -> Result<JsonObject, RouterError> {
        Ok(fallback.clone())
    }

    fn has_generated_content(&self, _chunks: &[Json]) -> bool {
        false
    }

    fn prepare_hidden(&self, hidden: JsonObject) -> PreparedHidden {
        PreparedHidden {
            hidden,
            headers: JsonObject::new(),
        }
    }

    fn adopted_hidden(&self, _prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
        None
    }

    fn apply_to_item(&self, _item: &mut Json, _prepared: &PreparedHidden) {}
}

struct StubStreams;

impl StreamWrappers for StubStreams {
    fn wrap(&self, _takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        Box::new(StubStream)
    }
}

struct StubStream;

#[async_trait]
impl RouterStream for StubStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(None)
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> JsonObject {
        JsonObject::new()
    }
}

struct StubReasoning;

impl ReasoningSteps for StubReasoning {
    fn drop_effort(&self, _deployment: &Deployment, _model: &str, _request: &mut RequestMap) {}

    fn params(&self, _deployment: &Deployment, _request: &RequestMap) -> JsonObject {
        JsonObject::new()
    }
}

struct StubCompaction;

struct StubCall;

impl Compaction for StubCompaction {
    fn begin(&self, _surface: &str) -> Arc<dyn CallCompaction> {
        Arc::new(StubCall)
    }
}

#[async_trait]
impl CallCompaction for StubCall {
    async fn arm(
        &self,
        _group: &str,
        _request: &RequestMap,
        _messages: &Json,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    fn pending(&self, _request: &RequestMap) -> bool {
        false
    }

    async fn compact(
        &self,
        _deployment: &Deployment,
        request: RequestMap,
    ) -> Result<RequestMap, RouterError> {
        Ok(request)
    }
}

struct StubMetrics;

impl RouterMetrics for StubMetrics {
    fn service_success(
        &self,
        _service: RouterService,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) {
    }

    fn track_deployment(&self, _deployment: &Deployment) {}
}

struct StubPrompts;

#[async_trait]
impl PromptManagement for StubPrompts {
    fn is_prompt_management_model(&self, _model: &str) -> bool {
        false
    }

    async fn factory(
        &self,
        _calls: PromptCalls<'_>,
        _request: RequestMap,
    ) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from(
            "no prompt management model is configured",
        ))
    }
}

struct FixedClock;

impl WrapperClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2023-11-14T22:13:20+00:00").expect("a fixed timestamp")
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

struct InstantBridge;

impl SyncBridge for InstantBridge {
    fn block_on(
        &self,
        future: Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + '_>>,
    ) -> Result<SyncAnswer, RouterError> {
        future
            .now_or_never()
            .expect("the fake fallback settles on its first poll")
    }
}

struct StubTarget;

#[async_trait]
impl CallTarget for StubTarget {
    fn name(&self) -> &'static str {
        "stub"
    }

    async fn call(
        &self,
        _request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        Err(CallError::from(plain_error(
            "the single calls never reach a call target",
        )))
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

pub(crate) struct Harness {
    pub(crate) router: RouterCompletion,
    pub(crate) calls: RouterSingleCalls,
    pub(crate) routing: Arc<FakeRouting>,
    pub(crate) fallbacks: Arc<FakeFallbacks>,
    pub(crate) blocking: Arc<FakeBlocking>,
    pub(crate) checks: Arc<FakeChecks>,
    pub(crate) clients: Arc<FakeClients>,
    pub(crate) scheduler: Arc<FakeScheduler>,
    pub(crate) executors: BTreeMap<String, Arc<FakeExecutor>>,
}

impl Harness {
    pub(crate) fn new(settings: RouterSettings, deployment: Deployment, names: &[&str]) -> Self {
        let built = Self::build(settings, deployment, names);
        built.expect("each call type is registered once")
    }

    pub(crate) fn build(
        settings: RouterSettings,
        deployment: Deployment,
        names: &[&str],
    ) -> Result<Self, DuplicateCallType> {
        let fakes = build_fakes(deployment, names);
        let router = RouterCompletion {
            parts: Arc::new(fakes.parts()),
            settings: Arc::new(settings),
            counters: Arc::new(Mutex::new(BTreeMap::new())),
        };
        let Fakes {
            routing,
            fallbacks,
            blocking,
            checks,
            clients,
            scheduler,
            executors,
            registered,
        } = fakes;
        let blocking_clone = Arc::clone(&blocking);
        let checks_clone = Arc::clone(&checks);
        let calls =
            RouterSingleCalls::new(router.clone(), blocking_clone, checks_clone, registered)?;
        Ok(Self {
            router,
            calls,
            routing,
            fallbacks,
            blocking,
            checks,
            clients,
            scheduler,
            executors,
        })
    }

    pub(crate) fn executor(&self, name: &str) -> &Arc<FakeExecutor> {
        let found = self.executors.get(name);
        found.expect("the harness registered the call type")
    }

    pub(crate) fn counts(&self, model: &str) -> CallCounts {
        let counters = lock(&self.router.counters);
        counters.get(model).copied().unwrap_or_default()
    }
}

struct Fakes {
    routing: Arc<FakeRouting>,
    fallbacks: Arc<FakeFallbacks>,
    blocking: Arc<FakeBlocking>,
    checks: Arc<FakeChecks>,
    clients: Arc<FakeClients>,
    scheduler: Arc<FakeScheduler>,
    executors: BTreeMap<String, Arc<FakeExecutor>>,
    registered: Vec<(String, Arc<dyn GenericCallExecutor>)>,
}

impl Fakes {
    fn parts(&self) -> RouterCompletionParts {
        let routing = Arc::clone(&self.routing);
        let fallbacks = Arc::clone(&self.fallbacks);
        let scheduler = Arc::clone(&self.scheduler);
        let clients = Arc::clone(&self.clients);
        RouterCompletionParts {
            routing,
            api_base: Arc::new(TestLookup),
            stamps: Arc::new(StubStamps),
            fallbacks,
            helpers: Arc::new(StubHelpers),
            streams: Arc::new(StubStreams),
            reasoning: Arc::new(StubReasoning),
            compaction: Arc::new(StubCompaction),
            scheduler,
            metrics: Arc::new(StubMetrics),
            clients,
            prompts: Arc::new(StubPrompts),
            silent: SilentExperiments {
                runtime: Handle::current(),
            },
            clock: Arc::new(FixedClock),
            metadata: Arc::new(NoMetadata),
            bridge: Arc::new(InstantBridge),
            async_target: Arc::new(StubTarget),
            sync_target: Arc::new(StubTarget),
        }
    }
}

fn build_fakes(deployment: Deployment, names: &[&str]) -> Fakes {
    let released = Arc::new(AtomicBool::new(false));
    let (executors, registered) = fake_executors(names, &released);
    Fakes {
        routing: fake_routing(deployment),
        fallbacks: fake_fallbacks(),
        blocking: fake_blocking(),
        checks: fake_checks(),
        clients: fake_clients(&released),
        scheduler: fake_scheduler(),
        executors,
        registered,
    }
}

fn fake_routing(deployment: Deployment) -> Arc<FakeRouting> {
    Arc::new(FakeRouting {
        deployment: Mutex::new(deployment),
        selection_error: Mutex::new(None),
        selections: Mutex::new(Vec::new()),
        selection_pick: Mutex::default(),
    })
}

fn fake_fallbacks() -> Arc<FakeFallbacks> {
    Arc::new(FakeFallbacks {
        updated: Mutex::new(Vec::new()),
        update_error: Mutex::new(None),
        runs: Mutex::new(Vec::new()),
        by_model: AtomicBool::new(false),
        failing_models: Mutex::new(BTreeSet::new()),
        attempts: Mutex::new(Vec::new()),
    })
}

fn fake_blocking() -> Arc<FakeBlocking> {
    Arc::new(FakeBlocking {
        retries: AtomicI64::new(0),
        runs: Mutex::new(Vec::new()),
    })
}

fn fake_checks() -> Arc<FakeChecks> {
    Arc::new(FakeChecks {
        checked: Mutex::new(Vec::new()),
        error: Mutex::new(None),
    })
}

fn fake_clients(released: &Arc<AtomicBool>) -> Arc<FakeClients> {
    Arc::new(FakeClients {
        updates: Mutex::new(Vec::new()),
        slots: Mutex::new(Vec::new()),
        give_slot: AtomicBool::new(false),
        released: Arc::clone(released),
        sync_client: Mutex::new(Json::Object(object(&[("name", text("sync-client"))]))),
        async_client: Mutex::new(Json::Object(object(&[("name", text("async-client"))]))),
    })
}

fn fake_scheduler() -> Arc<FakeScheduler> {
    Arc::new(FakeScheduler {
        priorities: Mutex::new(Vec::new()),
        requests: Mutex::new(Vec::new()),
    })
}

type FakeExecutors = (
    BTreeMap<String, Arc<FakeExecutor>>,
    Vec<(String, Arc<dyn GenericCallExecutor>)>,
);

fn fake_executors(names: &[&str], released: &Arc<AtomicBool>) -> FakeExecutors {
    let mut executors = BTreeMap::new();
    let mut registered = Vec::with_capacity(names.len());
    for name in names {
        let executor = Arc::new(FakeExecutor {
            calls: Mutex::new(Vec::new()),
            reply: Mutex::new(None),
            released: Some(Arc::clone(released)),
            released_at_call: Mutex::new(Vec::new()),
        });
        executors.insert((*name).to_owned(), Arc::clone(&executor));
        let shared: Arc<dyn GenericCallExecutor> = executor;
        registered.push(((*name).to_owned(), shared));
    }
    (executors, registered)
}
