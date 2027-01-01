use crate::router_completion::tests::{NoMetadata, TestLookup};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::details::{
    MidStreamFallbackDetails, MidStreamStatus, ResponseDetails, TimeoutDetails, TimeoutStatus,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use futures_util::future::FutureExt as _;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::task::yield_now;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::call_wrapper::error::{CallError, plain_error};
use crate::call_wrapper::ports::WrapperClock;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::router_completion::acompletion::RouterAsyncAttempt;
use crate::router_completion::ports::{
    CallCompaction, Compaction, CompletionTimeouts, DeploymentClients, ErrorStamps, FallbackRuns,
    HookStamps, PromptManagement, ReasoningSteps, RouterMetrics, Routing, Schedulers,
    StreamWrappers,
};
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, AttemptScope, CallCounts, Deployment, DeploymentSlot, FallbackRun,
    Picked, PromptCalls, RetryFailure, RouterChains, RouterError, RouterService, RouterStream,
    Selection, StreamTakeover, SyncAnswer, SyncAttempt, SyncBridge, SyncChunkStream,
};
use crate::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use crate::silent_experiment::SilentExperiments;

mod helpers;

use self::helpers::FakeHelpers;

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

pub(super) fn message(content: &str) -> Json {
    Json::Object(object(&[
        ("role", text("user")),
        ("content", text(content)),
    ]))
}

pub(super) fn chat_request(group: &str) -> RequestMap {
    request(&[
        ("model", text(group)),
        ("messages", Json::List(vec![message("hi")])),
    ])
}

pub(super) fn chunk(content: &str) -> Json {
    json(&format!(
        r#"{{"choices":[{{"index":0,"delta":{{"content":"{content}"}},"finish_reason":null}}]}}"#
    ))
}

pub(super) fn usage_chunk(prompt: u64, completion: u64) -> Json {
    let total = prompt.saturating_add(completion);
    json(&format!(
        r#"{{"choices":[],"usage":{{"prompt_tokens":{prompt},"completion_tokens":{completion},"total_tokens":{total}}}}}"#
    ))
}

pub(super) fn context(message: &str) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

pub(super) fn bad_gateway(message: &str) -> ErrorClass {
    ErrorClass::BadGateway(Box::new(context(message)))
}

pub(super) fn bad_request(message: &str) -> ErrorClass {
    ErrorClass::BadRequest(Box::new(ResponseDetails::from(context(message))))
}

pub(super) fn timeout_class(message: &str) -> ErrorClass {
    ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: context(message),
        original_status: TimeoutStatus::default(),
    }))
}

pub(super) fn mid_stream_error(
    original: ErrorClass,
    generated: &str,
    pre_first: bool,
) -> RouterError {
    let details = MidStreamFallbackDetails {
        context: context("provider failed mid-stream"),
        original_status: MidStreamStatus::default(),
        generated_content: generated.to_owned(),
        is_pre_first_chunk: pre_first,
    };
    let mut error = RouterError::from(ErrorClass::MidStreamFallback(Box::new(details)));
    error.original = Some(Box::new(original));
    error
}

pub(super) fn plain_class(message: &str) -> ErrorClass {
    plain_error(message)
}

pub(super) fn deployment(group: &str, model: &str) -> Deployment {
    Deployment {
        model_name: group.to_owned(),
        litellm_params: object(&[
            ("model", text(model)),
            ("api_base", text("https://dep.example")),
        ]),
        model_info: object(&[("id", text("dep-1"))]),
    }
}

pub(super) fn settings() -> RouterSettings {
    RouterSettings {
        cache_responses: false,
        default_priority: None,
        default_litellm_params: JsonObject::new(),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        expose_router_debug_in_errors: false,
    }
}

pub(super) fn counts(router: &RouterCompletion, model: &str) -> CallCounts {
    lock(&router.counters)
        .get(model)
        .copied()
        .unwrap_or_default()
}

pub(super) fn model_of(request: &RequestMap) -> Option<&str> {
    match request.get("model") {
        Some(Json::Text(model)) => Some(model),
        Some(_) | None => None,
    }
}

pub(super) fn hidden_param(body: &Json, name: &str) -> Option<Json> {
    let Json::Object(fields) = body else {
        return None;
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        return None;
    };
    hidden.get(name).cloned()
}

pub(super) async fn settle() {
    for _ in 0_u32..8_u32 {
        yield_now().await;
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

type CheckResult = Result<(), RouterError>;

pub(super) struct FakeRouting {
    pub deployment: Mutex<Deployment>,
    pub by_group: Mutex<BTreeMap<String, Deployment>>,
    pub selection_error: Mutex<Option<RouterError>>,
    pub selection_pick: Mutex<HookStamps>,
    pub blocked: AtomicBool,
    pub model_names: Mutex<Vec<String>>,
    pub model_ids: Mutex<Vec<String>>,
    pub selections: Mutex<Vec<String>>,
    pub callers: Mutex<Vec<Option<UserAPIKeyAuth>>>,
    pub checks: Mutex<Vec<String>>,
    pub sync_checks: Mutex<Vec<String>>,
}

impl FakeRouting {
    fn record_check(into: &Mutex<Vec<String>>, deployment: &Deployment) {
        lock(into).push(deployment.model_name.clone());
    }

    fn pick(&self, group: &str) -> Result<Deployment, RouterError> {
        let failure = lock(&self.selection_error).clone();
        if let Some(error) = failure {
            return Err(error);
        }
        let mapped = lock(&self.by_group).get(group).cloned();
        Ok(mapped.unwrap_or_else(|| lock(&self.deployment).clone()))
    }

    fn record(&self, selection: &Selection<'_>) {
        lock(&self.selections).push(selection.0.to_owned());
        lock(&self.callers).push(selection.4.cloned());
    }
}

#[async_trait]
impl Routing for FakeRouting {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.record(selection);
        self.pick(selection.0)
    }
    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.record(selection);
        self.pick(selection.0)
    }
    // the model a pre-routing hook stamped before the failing selection's route rides on the failure
    async fn select_for_retry(&self, selection: &Selection<'_>) -> Result<Picked, RetryFailure> {
        self.select_editing(selection)
            .await
            .map_err(|error| RetryFailure {
                error: Box::new(error),
                retry_skip_deployment_id: None,
                pre_routing: lock(&self.selection_pick).clone(),
            })
    }
    fn model_names_contains(&self, model: &str) -> bool {
        lock(&self.model_names).iter().any(|name| name == model)
    }

    fn has_model_id(&self, model: &str) -> bool {
        lock(&self.model_ids).iter().any(|name| name == model)
    }

    async fn check(&self, deployment: &Deployment, _request: &RequestMap) -> CheckResult {
        Self::record_check(&self.checks, deployment);
        Ok(())
    }

    async fn check_sync(&self, deployment: &Deployment, _request: &RequestMap) -> CheckResult {
        Self::record_check(&self.sync_checks, deployment);
        Ok(())
    }

    fn blocks(&self, _model: &str, _response: &Json, _request: &RequestMap) -> bool {
        self.blocked.load(Ordering::SeqCst)
    }
}

pub(super) struct FakeStamps {
    pub stamped: Mutex<Vec<String>>,
    pub requests: Mutex<Vec<RequestMap>>,
}

impl ErrorStamps for FakeStamps {
    fn stamp(&self, error: &mut RouterError, deployment: &Deployment, request: &RequestMap) {
        lock(&self.stamped).push(deployment.model_name.clone());
        lock(&self.requests).push(request.clone());
        error.num_retries = Some(3);
        error.failed_deployment_id = Some(deployment.model_name.clone());
    }
}

pub(super) struct FakeReasoning {
    pub dropped: Mutex<Vec<(String, String)>>,
}

impl ReasoningSteps for FakeReasoning {
    fn drop_effort(&self, deployment: &Deployment, model: &str, request: &mut RequestMap) {
        lock(&self.dropped).push((deployment.model_name.clone(), model.to_owned()));
        request.shift_remove("reasoning_effort");
    }

    fn params(&self, deployment: &Deployment, _request: &RequestMap) -> JsonObject {
        deployment.litellm_params.clone()
    }
}

#[derive(Clone)]
pub(super) struct CompactionRecord {
    pub surface: String,
    pub request: RequestMap,
}

pub(super) struct FakeCompaction {
    pub calls: Arc<Mutex<Vec<CompactionRecord>>>,
    pub begun: Mutex<Vec<String>>,
}

struct FakeCall {
    calls: Arc<Mutex<Vec<CompactionRecord>>>,
    surface: String,
}

impl Compaction for FakeCompaction {
    fn begin(&self, surface: &str) -> Arc<dyn CallCompaction> {
        lock(&self.begun).push(surface.to_owned());
        Arc::new(FakeCall {
            calls: Arc::clone(&self.calls),
            surface: surface.to_owned(),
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
        lock(&self.calls).push(CompactionRecord {
            surface: self.surface.clone(),
            request: request.clone(),
        });
        request.insert(String::from("compacted"), Json::Bool(true));
        Ok(request)
    }
}

pub(super) struct FakeScheduler {
    pub priorities: Mutex<Vec<i64>>,
    pub requests: Mutex<Vec<RequestMap>>,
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

pub(super) struct FakeMetrics {
    pub services: Mutex<Vec<RouterService>>,
    pub tracked: Mutex<Vec<String>>,
}

impl RouterMetrics for FakeMetrics {
    fn service_success(
        &self,
        service: RouterService,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) {
        lock(&self.services).push(service);
    }

    fn track_deployment(&self, deployment: &Deployment) {
        lock(&self.tracked).push(deployment.model_name.clone());
    }
}

pub(super) struct FakeClients {
    pub updates: Mutex<Vec<String>>,
    pub slot_requests: Mutex<Vec<String>>,
    pub give_slot: AtomicBool,
    pub released: Arc<AtomicBool>,
    pub sync_client_body: Mutex<Json>,
    pub async_client_body: Mutex<Json>,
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
        lock(&self.sync_client_body).clone()
    }

    fn async_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        lock(&self.async_client_body).clone()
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

#[derive(Clone, Copy)]
pub(super) enum PromptLeg {
    Canned,
    Direct,
    Routed,
}

pub(super) struct FakePrompts {
    pub managed: Mutex<Vec<String>>,
    pub factory_requests: Mutex<Vec<RequestMap>>,
    pub leg: Mutex<PromptLeg>,
}

#[async_trait]
impl PromptManagement for FakePrompts {
    fn is_prompt_management_model(&self, model: &str) -> bool {
        lock(&self.managed).iter().any(|name| name == model)
    }

    async fn factory(
        &self,
        calls: PromptCalls<'_>,
        request: RequestMap,
    ) -> Result<AsyncAnswer, RouterError> {
        lock(&self.factory_requests).push(request.clone());
        let leg = *lock(&self.leg);
        match leg {
            PromptLeg::Canned => {
                let body = object(&[("factory", Json::Bool(true))]);
                Ok(AsyncAnswer::Response(Box::new(Json::Object(body))))
            }
            PromptLeg::Direct => calls.direct(request).await,
            PromptLeg::Routed => calls.with_fallbacks(request).await,
        }
    }
}

pub(super) struct FakeFallbacks {
    pub updated: Mutex<Vec<String>>,
    pub runs: Mutex<Vec<FallbackRun>>,
    pub handles: Mutex<Vec<Option<LoggingHandle>>>,
    pub sync_runs: Mutex<Vec<FallbackRun>>,
    pub async_reply: Mutex<Option<Json>>,
    pub sync_answer: Mutex<Option<Result<SyncAnswer, RouterError>>>,
    pub run_gate: Mutex<Option<oneshot::Receiver<()>>>,
    pub chains: Mutex<RouterChains>,
    pub timeouts: Mutex<CompletionTimeouts>,
}

#[async_trait]
impl FallbackRuns for FakeFallbacks {
    fn update(&self, model: &str, _request: &mut RequestMap) -> Result<(), RouterError> {
        lock(&self.updated).push(model.to_owned());
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        let gate = lock(&self.run_gate).take();
        if let Some(receiver) = gate {
            receiver.await.expect("the test opens the mirror gate");
        }
        lock(&self.handles).push(attempt.logging().cloned());
        let recorded = (*run).clone();
        lock(&self.runs).push(recorded);
        let canned = lock(&self.async_reply).clone();
        match canned {
            Some(body) => Ok(AsyncAnswer::Response(Box::new(body))),
            None => attempt.call(run.request).await,
        }
    }

    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        lock(&self.handles).push(attempt.logging().cloned());
        lock(&self.sync_runs).push((*run).clone());
        let canned = lock(&self.sync_answer).take();
        if let Some(answer) = canned {
            return answer;
        }
        attempt.call(run.request).await
    }

    fn router_chains(&self) -> RouterChains {
        lock(&self.chains).clone()
    }

    fn router_timeouts(&self) -> CompletionTimeouts {
        *lock(&self.timeouts)
    }
}

#[derive(Clone)]
pub(super) struct TakeoverRecord {
    pub messages: Json,
    pub model: String,
    pub provider: Option<String>,
    pub hidden: JsonObject,
    pub run: FallbackRun,
    pub has_slot: bool,
    pub chunks: Vec<Json>,
    pub attempt: Arc<dyn AsyncAttempt>,
}

pub(super) struct FakeStreams {
    pub takeovers: Mutex<Vec<TakeoverRecord>>,
}

impl StreamWrappers for FakeStreams {
    fn wrap(&self, takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        let taken = *takeover;
        let chunks = match taken.stream.model_response {
            Json::List(items) => items,
            single @ (Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::Object(_)) => vec![single],
        };
        lock(&self.takeovers).push(TakeoverRecord {
            messages: taken.messages.clone(),
            model: taken.model.clone(),
            provider: taken.provider.clone(),
            hidden: taken.hidden.clone(),
            run: taken.run.clone(),
            has_slot: taken.slot.is_some(),
            chunks: chunks.clone(),
            attempt: Arc::clone(&taken.attempt),
        });
        Box::new(FakeRouterStream {
            hidden: taken.hidden,
            items: chunks.into_iter().collect(),
        })
    }
}

struct FakeRouterStream {
    hidden: JsonObject,
    items: VecDeque<Json>,
}

#[async_trait]
impl RouterStream for FakeRouterStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(self.items.pop_front())
    }

    async fn close(&mut self) {
        self.items.clear();
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
}

pub(super) struct ScriptTarget {
    pub name: &'static str,
    pub body: Json,
    pub seen: Mutex<Vec<RequestMap>>,
    pub handles: Mutex<Vec<Option<LoggingHandle>>>,
    pub queue: Mutex<VecDeque<Result<CallOutcome, CallError>>>,
    pub failures: Mutex<BTreeSet<String>>,
    pub streams: Mutex<BTreeMap<String, Vec<Json>>>,
    pub hanging: Mutex<BTreeSet<String>>,
}

impl ScriptTarget {
    pub(super) fn new(name: &'static str) -> Self {
        Self {
            name,
            body: Json::Object(object(&[("ok", Json::Bool(true))])),
            seen: Mutex::new(Vec::new()),
            handles: Mutex::new(Vec::new()),
            queue: Mutex::new(VecDeque::new()),
            failures: Mutex::new(BTreeSet::new()),
            streams: Mutex::new(BTreeMap::new()),
            hanging: Mutex::new(BTreeSet::new()),
        }
    }

    fn outcome(&self, request: &RequestMap) -> Result<CallOutcome, CallError> {
        let queued = lock(&self.queue).pop_front();
        if let Some(entry) = queued {
            return entry;
        }
        let model = model_of(request).map(str::to_owned);
        let failed = model
            .as_ref()
            .is_some_and(|name| lock(&self.failures).contains(name));
        if failed {
            return Err(CallError::from(plain_error("the provider is down")));
        }
        let stream = model
            .as_ref()
            .and_then(|name| lock(&self.streams).get(name).cloned());
        if let Some(chunks) = stream {
            return Ok(chat_stream(chunks));
        }
        Ok(CallOutcome::Response(self.body.clone()))
    }
}

#[async_trait]
impl CallTarget for ScriptTarget {
    fn name(&self) -> &str {
        self.name
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        lock(&self.seen).push(request.clone());
        lock(&self.handles).push(logging.cloned());
        if model_of(&request).is_some_and(|name| lock(&self.hanging).contains(name)) {
            pending::<()>().await;
        }
        self.outcome(&request)
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

pub(super) fn chat_stream(chunks: Vec<Json>) -> CallOutcome {
    CallOutcome::ChatStream(ChatStream {
        model_response: Json::List(chunks),
        json_mode: false,
        converted_from_mock: false,
        additional_headers: JsonObject::new(),
    })
}

pub(super) struct InstantBridge;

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

pub(super) struct ScriptedSource {
    pub items: VecDeque<Result<Json, RouterError>>,
    pub hidden: JsonObject,
    pub hidden_after_first: Option<JsonObject>,
    pub model: String,
    pub provider: Option<String>,
    pub closed: Arc<AtomicBool>,
}

pub(super) fn source(model: &str, items: Vec<Result<Json, RouterError>>) -> ScriptedSource {
    ScriptedSource {
        items: items.into_iter().collect(),
        hidden: object(&[("model_id", text("primary-dep"))]),
        hidden_after_first: None,
        model: model.to_owned(),
        provider: Some(String::from("openai")),
        closed: Arc::new(AtomicBool::new(false)),
    }
}

impl SyncChunkStream for ScriptedSource {
    fn next_chunk(&mut self) -> Option<Result<Json, RouterError>> {
        let item = self.items.pop_front();
        if matches!(&item, Some(Ok(_)))
            && let Some(hidden) = self.hidden_after_first.take()
        {
            self.hidden = hidden;
        }
        item
    }

    fn close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }
}

struct Fakes {
    routing: Arc<FakeRouting>,
    stamps: Arc<FakeStamps>,
    fallbacks: Arc<FakeFallbacks>,
    helpers: Arc<FakeHelpers>,
    streams: Arc<FakeStreams>,
    reasoning: Arc<FakeReasoning>,
    compaction: Arc<FakeCompaction>,
    scheduler: Arc<FakeScheduler>,
    metrics: Arc<FakeMetrics>,
    clients: Arc<FakeClients>,
    prompts: Arc<FakePrompts>,
    async_target: Arc<ScriptTarget>,
    sync_target: Arc<ScriptTarget>,
}

impl Fakes {
    fn parts(&self) -> RouterCompletionParts {
        let route = Arc::clone(&self.routing);
        let labels = Arc::clone(&self.stamps);
        let chains = Arc::clone(&self.fallbacks);
        let stream_helpers = Arc::clone(&self.helpers);
        let wrappers = Arc::clone(&self.streams);
        let effort = Arc::clone(&self.reasoning);
        let compactor = Arc::clone(&self.compaction);
        let queue = Arc::clone(&self.scheduler);
        let stats = Arc::clone(&self.metrics);
        let keys = Arc::clone(&self.clients);
        let templates = Arc::clone(&self.prompts);
        let first_caller = Arc::clone(&self.async_target);
        let second_caller = Arc::clone(&self.sync_target);
        RouterCompletionParts {
            routing: route,
            api_base: Arc::new(TestLookup),
            stamps: labels,
            fallbacks: chains,
            helpers: stream_helpers,
            streams: wrappers,
            reasoning: effort,
            compaction: compactor,
            scheduler: queue,
            metrics: stats,
            clients: keys,
            prompts: templates,
            silent: SilentExperiments {
                runtime: Handle::current(),
            },
            clock: Arc::new(FixedClock),
            metadata: Arc::new(NoMetadata),
            bridge: Arc::new(InstantBridge),
            async_target: first_caller,
            sync_target: second_caller,
        }
    }
}

fn build_fakes(deployment: Deployment) -> Fakes {
    Fakes {
        routing: fake_routing(deployment),
        stamps: fake_stamps(),
        fallbacks: fake_fallbacks(),
        helpers: fake_helpers(),
        streams: fake_streams(),
        reasoning: fake_reasoning(),
        compaction: fake_compaction(),
        scheduler: fake_scheduler(),
        metrics: fake_metrics(),
        clients: fake_clients(),
        prompts: fake_prompts(),
        async_target: Arc::new(ScriptTarget::new("_acompletion")),
        sync_target: Arc::new(ScriptTarget::new("_completion")),
    }
}

fn fake_routing(deployment: Deployment) -> Arc<FakeRouting> {
    Arc::new(FakeRouting {
        deployment: Mutex::new(deployment),
        by_group: Mutex::new(BTreeMap::new()),
        selection_error: Mutex::new(None),
        selection_pick: Mutex::default(),
        blocked: AtomicBool::new(false),
        model_names: Mutex::new(Vec::new()),
        model_ids: Mutex::new(Vec::new()),
        selections: Mutex::new(Vec::new()),
        callers: Mutex::new(Vec::new()),
        checks: Mutex::new(Vec::new()),
        sync_checks: Mutex::new(Vec::new()),
    })
}

fn fake_stamps() -> Arc<FakeStamps> {
    Arc::new(FakeStamps {
        stamped: Mutex::new(Vec::new()),
        requests: Mutex::new(Vec::new()),
    })
}

fn fake_fallbacks() -> Arc<FakeFallbacks> {
    Arc::new(FakeFallbacks {
        updated: Mutex::new(Vec::new()),
        runs: Mutex::new(Vec::new()),
        sync_runs: Mutex::new(Vec::new()),
        handles: Mutex::new(Vec::new()),
        async_reply: Mutex::new(None),
        sync_answer: Mutex::new(None),
        run_gate: Mutex::new(None),
        chains: Mutex::new(RouterChains::default()),
        timeouts: Mutex::new(CompletionTimeouts::PACKAGE_DEFAULT),
    })
}

fn fake_helpers() -> Arc<FakeHelpers> {
    Arc::new(FakeHelpers {
        calls: Mutex::new(Vec::new()),
    })
}

fn fake_streams() -> Arc<FakeStreams> {
    Arc::new(FakeStreams {
        takeovers: Mutex::new(Vec::new()),
    })
}

fn fake_reasoning() -> Arc<FakeReasoning> {
    Arc::new(FakeReasoning {
        dropped: Mutex::new(Vec::new()),
    })
}

fn fake_compaction() -> Arc<FakeCompaction> {
    Arc::new(FakeCompaction {
        calls: Arc::new(Mutex::new(Vec::new())),
        begun: Mutex::new(Vec::new()),
    })
}

fn fake_scheduler() -> Arc<FakeScheduler> {
    Arc::new(FakeScheduler {
        priorities: Mutex::new(Vec::new()),
        requests: Mutex::new(Vec::new()),
    })
}

fn fake_metrics() -> Arc<FakeMetrics> {
    Arc::new(FakeMetrics {
        services: Mutex::new(Vec::new()),
        tracked: Mutex::new(Vec::new()),
    })
}

fn fake_clients() -> Arc<FakeClients> {
    let give_slot = AtomicBool::new(false);
    let released = Arc::new(AtomicBool::new(false));
    Arc::new(FakeClients {
        updates: Mutex::new(Vec::new()),
        slot_requests: Mutex::new(Vec::new()),
        give_slot,
        released,
        sync_client_body: Mutex::new(text("sync-client")),
        async_client_body: Mutex::new(text("async-client")),
    })
}

fn fake_prompts() -> Arc<FakePrompts> {
    Arc::new(FakePrompts {
        managed: Mutex::new(Vec::new()),
        factory_requests: Mutex::new(Vec::new()),
        leg: Mutex::new(PromptLeg::Canned),
    })
}

pub(super) struct Harness {
    pub router: RouterCompletion,
    pub routing: Arc<FakeRouting>,
    pub stamps: Arc<FakeStamps>,
    pub fallbacks: Arc<FakeFallbacks>,
    pub helpers: Arc<FakeHelpers>,
    pub streams: Arc<FakeStreams>,
    pub reasoning: Arc<FakeReasoning>,
    pub compaction: Arc<FakeCompaction>,
    pub scheduler: Arc<FakeScheduler>,
    pub metrics: Arc<FakeMetrics>,
    pub clients: Arc<FakeClients>,
    pub prompts: Arc<FakePrompts>,
    pub async_target: Arc<ScriptTarget>,
    pub sync_target: Arc<ScriptTarget>,
}

impl Harness {
    // one attempt over a fresh compaction handle, as with_fallbacks begins one per call and the walk runs it
    pub(super) async fn attempt(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let attempt = RouterAsyncAttempt {
            router: self.router.clone(),
            compaction: self.router.parts.compaction.begin("chat"),
            scope: AttemptScope::default(),
        };
        attempt.call(request).await
    }

    pub(super) fn new(settings: RouterSettings, deployment: Deployment) -> Self {
        let fakes = build_fakes(deployment);
        let router = RouterCompletion {
            parts: Arc::new(fakes.parts()),
            settings: Arc::new(settings),
            counters: Arc::new(Mutex::new(BTreeMap::new())),
        };
        Self {
            router,
            routing: fakes.routing,
            stamps: fakes.stamps,
            fallbacks: fakes.fallbacks,
            helpers: fakes.helpers,
            streams: fakes.streams,
            reasoning: fakes.reasoning,
            compaction: fakes.compaction,
            scheduler: fakes.scheduler,
            metrics: fakes.metrics,
            clients: fakes.clients,
            prompts: fakes.prompts,
            async_target: fakes.async_target,
            sync_target: fakes.sync_target,
        }
    }
}
