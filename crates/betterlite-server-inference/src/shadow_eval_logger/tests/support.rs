#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::{
    GuardrailRequestSnapshot, LoggerEvent, SuccessCall,
};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::Number;
use tokio::sync::{Notify, mpsc};
use tokio_util::task::TaskTracker;

use crate::judge_targets::router::JudgeRouter;
use crate::shadow_calls::{ShadowRouter, ShadowRouterProvider};
use crate::shadow_eval_job_loading::jobs::{ActiveShadowEvalJob, ShadowEvalDirection};
use crate::shadow_eval_job_loading::loader::LoadedJobs;
use crate::shadow_eval_logger::logger::{ShadowEvalDeps, ShadowEvalLogger};
use crate::shadow_eval_logger::traits::{
    ActiveJobSource, SamplingClock, ShadowEvaluation, ShadowEvaluationCall, ShadowRouterAliases,
};
use crate::shadow_evaluation::pipeline::FunnelRecorder;

pub(super) const PAYLOAD: &str = r#"{
    "id": "chatcmpl-1",
    "trace_id": "trace-1",
    "session_id": "session-1",
    "call_type": "completion",
    "response_cost": 0.25,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 5,
    "prompt_tokens": 2,
    "completion_tokens": 3,
    "startTime": 1704067200.0,
    "endTime": 1704067201.5,
    "completionStartTime": 1704067200.5,
    "response_time": 1.0,
    "model_map_information": {"model_map_key": "", "model_map_value": null},
    "model": "gpt-4o",
    "api_base": "https://api.openai.com",
    "metadata": {"user_api_key_hash": "key-hash"},
    "cache_hit": false,
    "saved_cache_cost": 0.0,
    "request_tags": [],
    "model_parameters": {},
    "hidden_params": {}
}"#;

pub(super) fn payload() -> StandardLoggingPayload {
    serde_json::from_str(PAYLOAD).unwrap()
}

pub(super) fn event(payload: StandardLoggingPayload) -> LoggerEvent {
    event_with_snapshot(payload, None)
}

pub(super) fn event_with_snapshot(
    payload: StandardLoggingPayload,
    snapshot: Option<GuardrailRequestSnapshot>,
) -> LoggerEvent {
    LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: snapshot.map(Arc::new),
    }
}

pub(super) fn success_call(call_details: IndexMap<String, Json>, response: Json) -> SuccessCall {
    SuccessCall {
        call_details,
        response,
        message_logging_redacted: false,
        upstream: None,
    }
}

pub(super) fn request_metadata() -> IndexMap<String, Json> {
    IndexMap::from([(
        "user_api_key_hash".to_owned(),
        Json::Text("key-hash".to_owned()),
    )])
}

pub(super) fn call_details(metadata: IndexMap<String, Json>) -> IndexMap<String, Json> {
    let mut params = IndexMap::from([("metadata".to_owned(), Json::Object(metadata))]);
    params.insert(
        "proxy_server_request".to_owned(),
        Json::Object(IndexMap::from([(
            "body".to_owned(),
            Json::Object(IndexMap::from([
                ("model".to_owned(), Json::Text("claude-3".to_owned())),
                ("max_tokens".to_owned(), Json::Number(number(64))),
                ("messages".to_owned(), messages("what is 2+2?")),
            ])),
        )])),
    );
    IndexMap::from([
        ("model".to_owned(), Json::Text("claude-3".to_owned())),
        ("max_tokens".to_owned(), Json::Number(number(64))),
        ("messages".to_owned(), messages("what is 2+2?")),
        ("litellm_params".to_owned(), Json::Object(params)),
    ])
}

pub(super) fn messages(text: &str) -> Json {
    Json::List(vec![Json::Object(IndexMap::from([
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::Text(text.to_owned())),
    ]))])
}

pub(super) fn chat_response(text: &str) -> Json {
    Json::Object(IndexMap::from([
        ("id".to_owned(), Json::Text("chatcmpl-1".to_owned())),
        (
            "object".to_owned(),
            Json::Text("chat.completion".to_owned()),
        ),
        (
            "choices".to_owned(),
            Json::List(vec![Json::Object(IndexMap::from([
                (
                    "message".to_owned(),
                    Json::Object(IndexMap::from([
                        ("role".to_owned(), Json::Text("assistant".to_owned())),
                        ("content".to_owned(), Json::Text(text.to_owned())),
                    ])),
                ),
                ("finish_reason".to_owned(), Json::Text("stop".to_owned())),
            ]))]),
        ),
    ]))
}

pub(super) fn number(value: i64) -> Number {
    Number::from(value)
}

pub(super) fn guardrail_metadata(mode: &str) -> IndexMap<String, Json> {
    let mut metadata = request_metadata();
    metadata.insert(
        "standard_logging_guardrail_information".to_owned(),
        Json::List(vec![Json::Object(IndexMap::from([(
            "guardrail_mode".to_owned(),
            Json::Text(mode.to_owned()),
        )]))]),
    );
    metadata
}

pub(super) fn job(id: &str, arms: &[&str]) -> ActiveShadowEvalJob {
    ActiveShadowEvalJob {
        id: id.to_owned(),
        router_name: arms[0].to_owned(),
        arm_router_names: arms.iter().map(|arm| (*arm).to_owned()).collect(),
        models: BTreeSet::new(),
        direction: ShadowEvalDirection::Forward,
        baseline_model: None,
        shadow_percentage: 100.0_f64,
        judge_model: "judge-model".to_owned(),
        max_turns: 5,
        max_budget: None,
        ends_at: far_future(),
        attempts: 0,
        spend: Decimal::ZERO,
    }
}

pub(super) fn far_future() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2999-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

// the fixed clock reads the unix epoch, so a job ending there has already expired
pub(super) fn epoch() -> DateTime<Utc> {
    DateTime::from_timestamp(0, 0).unwrap()
}

pub(super) fn loaded(target: (&str, &str), jobs: Vec<ActiveShadowEvalJob>) -> LoadedJobs {
    LoadedJobs {
        jobs: BTreeMap::from([((target.0.to_owned(), target.1.to_owned()), jobs)]),
        refilled: false,
    }
}

pub(super) fn loaded_many(entries: Vec<((&str, &str), Vec<ActiveShadowEvalJob>)>) -> LoadedJobs {
    let mut jobs = BTreeMap::new();
    for ((kind, id), group) in entries {
        jobs.insert((kind.to_owned(), id.to_owned()), group);
    }
    LoadedJobs {
        jobs,
        refilled: false,
    }
}

pub(super) fn count(flag: bool) -> usize {
    usize::from(u8::from(flag))
}

pub(super) fn first_message_text(messages: &[Json]) -> String {
    let Some(Json::Object(message)) = messages.first() else {
        return String::new();
    };
    match message.get("content") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    }
}

pub(super) struct FixedClock;

impl SamplingClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::<Utc>::UNIX_EPOCH
    }
}

#[derive(Default)]
pub(super) struct JobsFake {
    pub(super) loaded: Mutex<LoadedJobs>,
    reads: Mutex<usize>,
}

impl JobsFake {
    pub(super) fn set(&self, loaded: LoadedJobs) {
        *self.loaded.lock().unwrap() = loaded;
    }

    pub(super) fn reads(&self) -> usize {
        *self.reads.lock().unwrap()
    }
}

#[async_trait]
impl ActiveJobSource for JobsFake {
    async fn read_jobs(&self, _now: DateTime<Utc>) -> LoadedJobs {
        let mut reads = self.reads.lock().unwrap();
        *reads = reads.saturating_add(1);
        drop(reads);
        self.loaded.lock().unwrap().clone()
    }
}

#[derive(Default)]
pub(super) struct FunnelFake {
    events: Mutex<Vec<(String, FunnelStage)>>,
}

impl FunnelFake {
    pub(super) fn events(&self) -> Vec<(String, FunnelStage)> {
        self.events.lock().unwrap().clone()
    }
}

impl FunnelRecorder for FunnelFake {
    fn record(&self, job_id: &str, stage: FunnelStage) {
        self.events.lock().unwrap().push((job_id.to_owned(), stage));
    }
}

#[derive(Default)]
pub(super) struct RouterFake {
    aliases: Mutex<BTreeMap<String, String>>,
}

impl RouterFake {
    pub(super) fn alias(&self, from: &str, to: &str) {
        self.aliases
            .lock()
            .unwrap()
            .insert(from.to_owned(), to.to_owned());
    }
}

impl ShadowRouterProvider for RouterFake {
    fn shadow_router(&self) -> Option<Arc<dyn ShadowRouter>> {
        None
    }

    fn judge_router(&self) -> Option<Arc<dyn JudgeRouter>> {
        None
    }
}

impl ShadowRouterAliases for RouterFake {
    fn model_group_aliases(&self) -> BTreeMap<String, String> {
        self.aliases.lock().unwrap().clone()
    }
}

#[derive(Default)]
pub(super) struct EvaluationFake {
    calls: Mutex<Vec<ShadowEvaluationCall>>,
    started: Mutex<Option<mpsc::Sender<()>>>,
    gate: Mutex<Option<Arc<Notify>>>,
}

impl EvaluationFake {
    pub(super) fn calls(&self) -> Vec<ShadowEvaluationCall> {
        self.calls.lock().unwrap().clone()
    }

    // the pipeline signals on this bounded channel when it starts
    pub(super) fn signal(&self) -> mpsc::Receiver<()> {
        let (sender, receiver) = mpsc::channel(16);
        *self.started.lock().unwrap() = Some(sender);
        receiver
    }

    // the pipeline parks on this gate until the test opens it
    pub(super) fn gate(&self) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        *self.gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }
}

#[async_trait]
impl ShadowEvaluation for EvaluationFake {
    async fn evaluate(&self, call: ShadowEvaluationCall) {
        self.calls.lock().unwrap().push(call);
        let started = self.started.lock().unwrap().clone();
        if let Some(sender) = started
            && sender.send(()).await.is_err()
        {
            return;
        }
        let gate = self.gate.lock().unwrap().clone();
        if let Some(waiter) = gate {
            waiter.notified().await;
        }
    }
}

pub(super) struct PanicEvaluation;

#[async_trait]
impl ShadowEvaluation for PanicEvaluation {
    async fn evaluate(&self, _call: ShadowEvaluationCall) {
        panic!("the shadow pipeline panicked");
    }
}

pub(super) struct Fixture {
    pub(super) logger: Arc<ShadowEvalLogger>,
    pub(super) funnel: Arc<FunnelFake>,
    pub(super) jobs: Arc<JobsFake>,
    pub(super) router: Arc<RouterFake>,
    pub(super) evaluation: Arc<EvaluationFake>,
    pub(super) tracker: TaskTracker,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let evaluation = Arc::new(EvaluationFake::default());
        let pipeline: Arc<dyn ShadowEvaluation> = Arc::<EvaluationFake>::clone(&evaluation);
        Self::wired(pipeline, evaluation)
    }

    // the logger spawns on `pipeline`; `evaluation` stays an idle recorder for the tests that never read it
    pub(super) fn with_pipeline(pipeline: Arc<dyn ShadowEvaluation>) -> Self {
        Self::wired(pipeline, Arc::new(EvaluationFake::default()))
    }

    fn wired(pipeline: Arc<dyn ShadowEvaluation>, evaluation: Arc<EvaluationFake>) -> Self {
        let jobs = Arc::new(JobsFake::default());
        let funnel = Arc::new(FunnelFake::default());
        let router = Arc::new(RouterFake::default());
        let tracker = TaskTracker::new();
        let logger = Arc::new(ShadowEvalLogger::new(ShadowEvalDeps {
            jobs: Arc::<JobsFake>::clone(&jobs),
            funnel: Arc::<FunnelFake>::clone(&funnel),
            router: Arc::<RouterFake>::clone(&router),
            evaluation: pipeline,
            clock: Arc::new(FixedClock),
            tasks: tracker.clone(),
        }));
        Self {
            logger,
            funnel,
            jobs,
            router,
            evaluation,
            tracker,
        }
    }

    pub(super) async fn run(&self, event: LoggerEvent, call: SuccessCall) {
        self.logger
            .async_log_success_call(Arc::new(event), Arc::new(call))
            .await
            .unwrap();
    }

    pub(super) async fn finish(&self) {
        self.tracker.close();
        self.tracker.wait().await;
    }
}

// one success logged with the fixture's chat response, for the tests that only read its effects
pub(super) async fn log_success(
    fixture: &Fixture,
    request: StandardLoggingPayload,
    metadata: IndexMap<String, Json>,
) {
    fixture
        .run(
            event(request),
            success_call(call_details(metadata), chat_response("4")),
        )
        .await;
}
