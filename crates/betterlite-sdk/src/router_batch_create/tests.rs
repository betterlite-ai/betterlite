#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use rstest::rstest;
use tokio::runtime::Handle;
use tracing::field::{Field, Visit};
use tracing::subscriber::set_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use super::RouterBatchCreate;
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::{CallError, plain_error};
use crate::call_wrapper::ports::WrapperClock;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::ports::{
    Compaction, DeploymentClients, ErrorStamps, FallbackRuns, FallbackStreamHelpers,
    PromptManagement, ReasoningSteps, RouterMetrics, Routing, Schedulers, StreamWrappers,
};
use crate::router_completion::tests::TestLookup;
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, CallCounts, Deployment, DeploymentSlot, FallbackRun, PreparedHidden,
    PromptCalls, RouterError, RouterService, RouterStream, Selection, StreamTakeover, SyncAnswer,
    SyncAttempt, SyncBridge,
};
use crate::router_completion::{
    ATTEMPTED_TARGETS, RouterCompletion, RouterCompletionParts, RouterSettings,
};
use crate::router_generic::RouterGenericParts;
use crate::router_generic::ports::{
    EndpointModels, FallbackControls, GenericAttempt, GenericDeployments, GenericFallbacks,
    GenericProviders, MessagesCall, MessagesCallAnswer, MessagesEntry, MessagesEntryCall,
    RefusalChecks,
};
use crate::silent_experiment::SilentExperiments;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Prepare,
    Walk,
    Select,
    Update,
    Client,
    Lookup,
    Acquire,
    Check,
    Execute,
    Release,
}

struct Scenario {
    fail: Option<Stage>,
    unknown: bool,
    deployment: Deployment,
    effective_info: Json,
    specific: Option<String>,
    limited: bool,
    events: Arc<Mutex<Vec<Stage>>>,
    calls: Mutex<Vec<GenericRequest>>,
    counters: Arc<Mutex<BTreeMap<String, CallCounts>>>,
}

impl Scenario {
    fn fixture() -> Self {
        Self {
            fail: None,
            unknown: false,
            deployment: Deployment {
                model_name: String::from("jobs"),
                litellm_params: serde_json::from_str(
                    r#"{"model":"service/batch","custom_llm_provider":"declared","caching":false,"endpoint":"configured","api_version":"v1","client":"stale"}"#,
                ).unwrap(),
                model_info: serde_json::from_str(r#"{"id":"configured"}"#).unwrap(),
            },
            effective_info: serde_json::from_str(r#"{"id":"updated"}"#).unwrap(),
            specific: None,
            limited: true,
            events: Arc::default(),
            calls: Mutex::default(),
            counters: Arc::default(),
        }
    }

    fn step(&self, stage: Stage) -> Result<(), RouterError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(stage);
        if self.fail == Some(stage) {
            return Err(RouterError::from(format!("failed at {stage:?}")));
        }
        Ok(())
    }

    fn router(self: &Arc<Self>) -> RouterBatchCreate {
        let fallbacks = Arc::clone(self);
        let deployments = Arc::clone(self);
        let providers = Arc::clone(self);
        let completion = RouterCompletion {
            parts: Arc::new(self.parts()),
            settings: Arc::new(RouterSettings {
                cache_responses: true,
                fallbacks: serde_json::from_str(r#"[{"jobs":["backup"]}]"#).unwrap(),
                default_priority: None,
                default_litellm_params: JsonObject::new(),
                context_window_fallbacks: Json::Null,
                content_policy_fallbacks: Json::Null,
                expose_router_debug_in_errors: false,
            }),
            counters: Arc::clone(&self.counters),
        };
        let generic = RouterGenericParts {
            completion,
            fallbacks,
            deployments,
            providers,
            endpoints: Arc::new(Unused),
            controls: Arc::new(Unused),
            refusal: Arc::new(Unused),
            messages: Arc::new(Unused),
            entry: Arc::new(Unused),
        };
        let executor = Arc::clone(self);
        RouterBatchCreate::new(generic, executor)
    }

    fn parts(self: &Arc<Self>) -> RouterCompletionParts {
        let routing = Arc::clone(self);
        let clients = Arc::clone(self);
        RouterCompletionParts {
            routing,
            clients,
            api_base: Arc::new(TestLookup),
            stamps: Arc::new(Unused),
            fallbacks: Arc::new(Unused),
            helpers: Arc::new(Unused),
            streams: Arc::new(Unused),
            reasoning: Arc::new(Unused),
            compaction: Arc::new(Unused),
            scheduler: Arc::new(Unused),
            metrics: Arc::new(Unused),
            prompts: Arc::new(Unused),
            silent: SilentExperiments {
                runtime: Handle::current(),
            },
            clock: Arc::new(Unused),
            bridge: Arc::new(Unused),
            async_target: Arc::new(Unused),
            sync_target: Arc::new(Unused),
        }
    }

    fn assert_update_target(&self, deployment: &Deployment, function_name: &str) {
        assert_eq!(function_name, "_acreate_batch");
        assert_eq!(deployment, &self.deployment);
    }

    fn assert_selection(&self, selection: &Selection<'_>) {
        assert_eq!(selection.0, "jobs");
        let messages: Json =
            serde_json::from_str(r#"[{"role":"user","content":"files-api-fake-text"}]"#).unwrap();
        assert_eq!(selection.1, &messages);
        assert_eq!(selection.2, self.specific.as_deref());
        assert!(!selection.3.contains_key("specific_deployment"));
        assert!(!selection.3.contains_key("model"));
        assert!(selection.3.contains_key("litellm_metadata"));
    }

    fn assert_updated(&self, deployment: &Deployment, request: &RequestMap) {
        assert_eq!(deployment, &self.deployment);
        assert_eq!(request.get("model_info"), Some(&self.effective_info));
    }

    fn assert_counts(&self, total: u64, success: u64, fail: u64) {
        let mut wanted = BTreeMap::new();
        if total > 0 {
            wanted.insert(
                String::from("service/batch"),
                CallCounts {
                    total,
                    success,
                    fail: 0,
                },
            );
        }
        if fail > 0 {
            wanted.insert(
                String::from("jobs"),
                CallCounts {
                    total: 0,
                    success: 0,
                    fail,
                },
            );
        }
        assert_eq!(*self.counters.lock().unwrap(), wanted);
    }

    async fn failure(self: &Arc<Self>, request: RequestMap) -> Box<GenericFailure> {
        let answer = self.router().acreate_batch("jobs", request).await;
        let Err(GenericError::Failed(error)) = answer else {
            panic!("expected a batch error");
        };
        error
    }
}

fn assert_prepared(model: &str, request: &RequestMap, metadata_key: &str) {
    assert_eq!(model, "jobs");
    assert_eq!(
        request.get("model"),
        Some(&Json::Text(String::from("jobs")))
    );
    assert_eq!(
        request.get("original_function"),
        Some(&Json::Text(String::from("_acreate_batch")))
    );
    assert_eq!(metadata_key, "litellm_metadata");
}

fn assert_walk(request: &RequestMap, fallbacks: &Json) {
    assert!(request.contains_key("litellm_metadata"));
    let configured: Json = serde_json::from_str(r#"[{"jobs":["backup"]}]"#).unwrap();
    assert_eq!(fallbacks, request.get("fallbacks").unwrap_or(&configured));
}

#[async_trait]
impl GenericFallbacks for Scenario {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        self.step(Stage::Prepare)?;
        assert_prepared(model, request, metadata_key);
        request.insert(metadata_key.to_owned(), Json::Object(JsonObject::new()));
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        self.step(Stage::Walk)
            .map_err(|error| GenericError::from(error.class))?;
        let mut request = run.request;
        assert_walk(&request, &run.fallbacks);
        request.shift_remove("fallbacks");
        request.shift_remove("original_function");
        request.insert(ATTEMPTED_TARGETS.to_owned(), Json::List(Vec::new()));
        attempt.call(request).await
    }
}

#[async_trait]
impl Routing for Scenario {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.step(Stage::Select).map_err(|mut error| {
            error.failed_deployment_id = Some(String::from("earlier"));
            error
        })?;
        self.assert_selection(selection);
        Ok(self.deployment.clone())
    }

    async fn check(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<(), RouterError> {
        self.assert_updated(deployment, request);
        self.step(Stage::Check)
    }

    async fn select_sync(&self, _: &Selection<'_>) -> Result<Deployment, RouterError> {
        Err(RouterError::from("unexpected sync selection"))
    }
    fn model_names_contains(&self, _: &str) -> bool {
        panic!("model list")
    }
    fn has_model_id(&self, _: &str) -> bool {
        panic!("model id")
    }
    async fn check_sync(&self, _: &Deployment, _: &RequestMap) -> Result<(), RouterError> {
        Err(RouterError::from("unexpected sync check"))
    }
    fn blocks(&self, _: &str, _: &Json, _: &RequestMap) -> bool {
        panic!("content policy")
    }
}

impl GenericDeployments for Scenario {
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        function_name: &str,
    ) -> Result<(), RouterError> {
        self.assert_update_target(deployment, function_name);
        request.insert(String::from("model_info"), self.effective_info.clone());
        self.step(Stage::Update)
    }
}

impl GenericProviders for Scenario {
    fn provider(&self, litellm_params: &JsonObject) -> Option<String> {
        self.step(Stage::Lookup).ok()?;
        assert_eq!(litellm_params, &self.deployment.litellm_params);
        self.assert_counts(1, 0, 0);
        Some(String::from("inferred"))
    }
}

struct Slot(Arc<Mutex<Vec<Stage>>>);

impl DeploymentSlot for Slot {
    fn release(self: Box<Self>) {
        self.0.lock().unwrap().push(Stage::Release);
    }
}

impl DeploymentClients for Scenario {
    fn update(&self, _: &Deployment, _: &mut RequestMap) -> Result<(), RouterError> {
        Err(RouterError::from("unexpected chat update"))
    }
    fn sync_client(&self, _: &Deployment, _: &RequestMap) -> Json {
        panic!("sync client")
    }

    fn async_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.step(Stage::Client).unwrap();
        self.assert_updated(deployment, request);
        self.assert_counts(0, 0, 0);
        Json::Text(String::from("cached client"))
    }

    fn slot(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        self.step(Stage::Acquire)?;
        self.assert_updated(deployment, request);
        if self.limited {
            return Ok(Some(Box::new(Slot(Arc::clone(&self.events)))));
        }
        Ok(None)
    }
}

#[async_trait]
impl GenericCallExecutor for Scenario {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        self.assert_counts(1, 0, 0);
        if self.unknown {
            return Err(GenericError::UnknownCallType(String::from("acreate_batch")));
        }
        if self.step(Stage::Execute).is_err() {
            return Err(GenericError::Failed(Box::new(GenericFailure {
                cause: FailureCause::Class(plain_error("provider refused batch")),
                failed_deployment_id: Some(String::from("earlier")),
                retry_skip_deployment_id: None,
                response_headers: None,
            })));
        }
        Ok(GenericOutcome::Bytes(vec![5, 7]))
    }
}

const ORDER: [Stage; 10] = [
    Stage::Prepare,
    Stage::Walk,
    Stage::Select,
    Stage::Update,
    Stage::Client,
    Stage::Lookup,
    Stage::Acquire,
    Stage::Check,
    Stage::Execute,
    Stage::Release,
];

#[tokio::test]
async fn creates_on_selected_model() {
    let mut setup = Scenario::fixture();
    setup.specific = Some(String::from("jobs"));
    let scenario = Arc::new(setup);
    let request = serde_json::from_str(
        r#"{"model":"old","specific_deployment":true,"input_file_id":"file","fallbacks":[],"metadata":{"caller":"kept"}}"#,
    ).unwrap();
    let result = scenario
        .router()
        .acreate_batch("jobs", request)
        .await
        .unwrap();
    let GenericOutcome::Bytes(bytes) = result else {
        panic!("the executor result changed");
    };
    assert_eq!(bytes, [5, 7]);
    let calls = scenario.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_type, "acreate_batch");
    let expected: RequestMap = serde_json::from_str(
        r#"{"model":"service/batch","custom_llm_provider":"declared","caching":true,"endpoint":"configured","api_version":"v1","input_file_id":"file","metadata":{"caller":"kept"},"litellm_metadata":{},"model_info":{"id":"updated"}}"#,
    ).unwrap();
    assert_eq!(calls[0].args, expected);
    assert_eq!(*scenario.events.lock().unwrap(), ORDER);
    scenario.assert_counts(1, 1, 0);
}

#[rstest]
#[case::absent(None, Json::Null)]
#[case::null(Some(Json::Null), Json::Bool(false))]
#[tokio::test]
async fn infers_provider_without_limit(#[case] declared: Option<Json>, #[case] specific: Json) {
    let mut setup = Scenario::fixture();
    setup.limited = false;
    let params = &mut setup.deployment.litellm_params;
    params.shift_remove("custom_llm_provider");
    if let Some(value) = declared {
        params.insert(String::from("custom_llm_provider"), value);
    }
    let scenario = Arc::new(setup);
    let request = RequestMap::from([(String::from("specific_deployment"), specific)]);
    scenario
        .router()
        .acreate_batch("jobs", request)
        .await
        .unwrap();
    let calls = scenario.calls.lock().unwrap();
    assert_eq!(
        calls[0].args.get("custom_llm_provider"),
        Some(&Json::Text(String::from("inferred")))
    );
    assert_eq!(*scenario.events.lock().unwrap(), &ORDER[..9]);
    scenario.assert_counts(1, 1, 0);
}

#[tokio::test]
async fn empty_provider_uses_lookup() {
    let mut setup = Scenario::fixture();
    setup.deployment.litellm_params.insert(
        String::from("custom_llm_provider"),
        Json::Text(String::new()),
    );
    let scenario = Arc::new(setup);
    scenario
        .router()
        .acreate_batch("jobs", RequestMap::new())
        .await
        .unwrap();
    let calls = scenario.calls.lock().unwrap();
    assert_eq!(
        calls[0].args.get("custom_llm_provider"),
        Some(&Json::Text(String::from("inferred")))
    );
    assert_eq!(*scenario.events.lock().unwrap(), ORDER);
}

#[tokio::test]
async fn request_wins_over_defaults() {
    let scenario = Arc::new(Scenario::fixture());
    let request: RequestMap = serde_json::from_str(
        r#"{"custom_llm_provider":"caller","caching":false,"endpoint":"override","client":"supplied"}"#,
    ).unwrap();
    scenario
        .router()
        .acreate_batch("jobs", request.clone())
        .await
        .unwrap();
    let calls = scenario.calls.lock().unwrap();
    let sent = &calls[0].args;
    assert_eq!(
        sent.get("custom_llm_provider"),
        request.get("custom_llm_provider")
    );
    assert_eq!(sent.get("caching"), request.get("caching"));
    assert_eq!(sent.get("endpoint"), request.get("endpoint"));
    assert_eq!(sent.get("client"), request.get("client"));
    assert_eq!(*scenario.events.lock().unwrap(), ORDER);
}

#[rstest]
#[case::prepare(Stage::Prepare, 0, None)]
#[case::walk(Stage::Walk, 0, None)]
#[case::selection(Stage::Select, 0, None)]
#[case::update(Stage::Update, 0, Some("updated"))]
#[case::lookup(Stage::Lookup, 1, Some("updated"))]
#[case::slot(Stage::Acquire, 1, Some("updated"))]
#[case::check(Stage::Check, 1, Some("updated"))]
#[case::executor(Stage::Execute, 1, Some("updated"))]
#[tokio::test]
async fn failure_at_each_stage(
    #[case] stage: Stage,
    #[case] total: u64,
    #[case] skip: Option<&str>,
) {
    let mut setup = Scenario::fixture();
    setup.fail = Some(stage);
    let scenario = Arc::new(setup);
    let error = scenario.failure(RequestMap::new()).await;
    assert_eq!(error.retry_skip_deployment_id.as_deref(), skip);
    let failed = !matches!(stage, Stage::Prepare | Stage::Walk);
    scenario.assert_counts(total, 0, u64::from(failed));
    let mut expected = Vec::new();
    let end = ORDER.iter().position(|step| *step == stage).unwrap();
    expected.extend_from_slice(&ORDER[..=end]);
    if matches!(stage, Stage::Check | Stage::Execute) {
        expected.push(Stage::Release);
    }
    assert_eq!(*scenario.events.lock().unwrap(), expected);
    let FailureCause::Class(class) = error.cause else {
        panic!("expected the original class");
    };
    if stage == Stage::Lookup {
        let ErrorClass::BadRequest(details) = class else {
            panic!("expected provider error");
        };
        assert_eq!(details.model.as_deref(), Some("service/batch"));
        assert_eq!(details.provider.as_deref(), Some(""));
        assert_eq!(details.status.0, 400);
    } else if stage == Stage::Execute {
        assert_eq!(class, plain_error("provider refused batch"));
        assert_eq!(error.failed_deployment_id.as_deref(), Some("earlier"));
    } else {
        assert_eq!(class, plain_error(&format!("failed at {stage:?}")));
    }
}

#[rstest]
#[case::absent("{}")]
#[case::empty(r#"{"id":""}"#)]
#[case::null(r#"{"id":null}"#)]
#[case::number(r#"{"id":1}"#)]
#[case::no_object("null")]
#[tokio::test]
async fn failure_ignores_invalid_ids(#[case] info: &str) {
    let mut setup = Scenario::fixture();
    setup.fail = Some(Stage::Execute);
    setup.effective_info = serde_json::from_str(info).unwrap();
    let scenario = Arc::new(setup);
    let failure = scenario.failure(RequestMap::new()).await;
    assert_eq!(failure.retry_skip_deployment_id, None);
    scenario.assert_counts(1, 0, 1);
}

#[tokio::test]
async fn failure_on_invalid_flag() {
    let scenario = Arc::new(Scenario::fixture());
    let failure = scenario
        .failure(serde_json::from_str(r#"{"specific_deployment":"yes"}"#).unwrap())
        .await;
    let FailureCause::Argument { key, expected } = failure.cause else {
        panic!("expected argument error");
    };
    assert_eq!(key, "specific_deployment");
    assert_eq!(expected, "a boolean");
    assert_eq!(failure.retry_skip_deployment_id, None);
    scenario.assert_counts(0, 0, 1);
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<(Level, String)>>>);

struct Fields(Vec<String>);

impl Visit for Fields {
    fn record_debug(&mut self, _: &Field, value: &dyn Debug) {
        self.0.push(format!("{value:?}"));
    }
}

impl<S: Subscriber> Layer<S> for Logs {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields(Vec::new());
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap()
            .push((*event.metadata().level(), fields.0.join(" ")));
    }
}

#[tokio::test]
async fn logs_only_the_deployed_model() {
    let logs = Logs::default();
    let _guard = set_default(tracing_subscriber::registry().with(logs.clone()));
    let scenario = Arc::new(Scenario::fixture());
    let request = serde_json::from_str(r#"{"input_file_id":"private-file"}"#).unwrap();
    scenario
        .router()
        .acreate_batch("jobs", request)
        .await
        .unwrap();
    assert_eq!(
        *logs.0.lock().unwrap(),
        [(
            Level::INFO,
            String::from("litellm.acreate_batch(model=service/batch) 200 OK")
        )]
    );
}

#[tokio::test]
async fn failure_does_not_log_request() {
    let logs = Logs::default();
    let _guard = set_default(tracing_subscriber::registry().with(logs.clone()));
    let mut setup = Scenario::fixture();
    setup.fail = Some(Stage::Execute);
    let scenario = Arc::new(setup);
    let request = serde_json::from_str(r#"{"input_file_id":"private-file"}"#).unwrap();
    let failure = scenario.failure(request).await;
    assert_eq!(failure.retry_skip_deployment_id.as_deref(), Some("updated"));
    assert!(logs.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failure_preserves_unknown_call() {
    let mut setup = Scenario::fixture();
    setup.unknown = true;
    let scenario = Arc::new(setup);
    let answer = scenario
        .router()
        .acreate_batch("jobs", RequestMap::new())
        .await;
    let Err(GenericError::UnknownCallType(name)) = answer else {
        panic!("expected unknown call type");
    };
    assert_eq!(name, "acreate_batch");
    scenario.assert_counts(1, 0, 1);
}

#[tokio::test]
async fn failure_missing_model() {
    let mut setup = Scenario::fixture();
    setup.deployment.litellm_params.shift_remove("model");
    let scenario = Arc::new(setup);
    let error = scenario.failure(RequestMap::new()).await;
    let FailureCause::Argument { key, expected } = error.cause else {
        panic!("expected argument error");
    };
    assert_eq!(key, "model");
    assert_eq!(expected, "a string");
    assert_eq!(*scenario.events.lock().unwrap(), &ORDER[..3]);
    scenario.assert_counts(0, 0, 1);
}

#[tokio::test]
async fn failure_invalid_provider() {
    let mut setup = Scenario::fixture();
    setup
        .deployment
        .litellm_params
        .insert(String::from("custom_llm_provider"), Json::Bool(false));
    let scenario = Arc::new(setup);
    let error = scenario.failure(RequestMap::new()).await;
    let FailureCause::Argument { key, expected } = error.cause else {
        panic!("expected provider argument error");
    };
    assert_eq!(key, "custom_llm_provider");
    assert_eq!(expected, "a string");
    assert_eq!(error.retry_skip_deployment_id.as_deref(), Some("updated"));
    scenario.assert_counts(1, 0, 1);
}

#[tokio::test]
async fn failure_without_hop_model() {
    let scenario = Arc::new(Scenario::fixture());
    let router = scenario.router();
    let answer = router.attempt.call(RequestMap::new()).await;
    let Err(GenericError::Failed(error)) = answer else {
        panic!("expected a missing model error");
    };
    let FailureCause::Argument { key, expected } = error.cause else {
        panic!("expected argument error");
    };
    assert_eq!(key, "model");
    assert_eq!(expected, "a string");
    scenario.assert_counts(0, 0, 0);
    assert!(scenario.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failure_keeps_selection_error() {
    let mut setup = Scenario::fixture();
    setup.fail = Some(Stage::Select);
    let scenario = Arc::new(setup);
    let error = scenario.failure(RequestMap::new()).await;
    let FailureCause::Class(class) = error.cause else {
        panic!("expected selection class");
    };
    assert_eq!(class, plain_error("failed at Select"));
    assert_eq!(error.failed_deployment_id.as_deref(), Some("earlier"));
    assert_eq!(error.retry_skip_deployment_id, None);
    scenario.assert_counts(0, 0, 1);
}

struct Unused;

impl ErrorStamps for Unused {
    fn stamp(&self, _: &mut RouterError, _: &Deployment, _: &RequestMap) {
        panic!("chat stamps")
    }
}

#[async_trait]
impl FallbackRuns for Unused {
    fn update(&self, _: &str, _: &mut RequestMap) -> Result<(), RouterError> {
        Err(RouterError::from("unexpected chat update"))
    }
    async fn run(
        &self,
        _: Box<FallbackRun>,
        _: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from("unexpected chat attempt"))
    }
    async fn run_sync(
        &self,
        _: Box<FallbackRun>,
        _: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        Err(RouterError::from("unexpected sync attempt"))
    }
}

impl StreamWrappers for Unused {
    fn wrap(&self, _: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        panic!("stream wrapper")
    }
}

impl FallbackStreamHelpers for Unused {
    fn partial_usage(&self, _: &[Json]) -> Option<JsonObject> {
        panic!("partial usage")
    }
    fn combine_usage(&self, _: &JsonObject, _: &JsonObject) -> Result<JsonObject, RouterError> {
        Err(RouterError::from("unexpected combine usage"))
    }
    fn has_generated_content(&self, _: &[Json]) -> bool {
        panic!("generated content")
    }
    fn prepare_hidden(&self, _: JsonObject) -> PreparedHidden {
        panic!("prepare hidden")
    }
    fn adopted_hidden(&self, _: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
        panic!("adopt hidden")
    }
    fn apply_to_item(&self, _: &mut Json, _: &PreparedHidden) {
        panic!("apply hidden")
    }
}

impl ReasoningSteps for Unused {
    fn drop_effort(&self, _: &Deployment, _: &str, _: &mut RequestMap) {
        panic!("effort")
    }
    fn params(&self, _: &Deployment, _: &RequestMap) -> JsonObject {
        panic!("reasoning")
    }
}

#[async_trait]
impl Compaction for Unused {
    async fn compact(
        &self,
        _: &Deployment,
        _: RequestMap,
        _: &str,
    ) -> Result<RequestMap, RouterError> {
        Err(RouterError::from("unexpected compaction"))
    }
}

#[async_trait]
impl Schedulers for Unused {
    async fn schedule(
        &self,
        _: RequestMap,
        _: i64,
        _: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from("unexpected priority scheduling"))
    }
}

impl RouterMetrics for Unused {
    fn service_success(
        &self,
        _: RouterService,
        _: DateTime<FixedOffset>,
        _: DateTime<FixedOffset>,
    ) {
        panic!("completion metrics")
    }
    fn track_deployment(&self, _: &Deployment) {
        panic!("deployment metrics")
    }
}

#[async_trait]
impl PromptManagement for Unused {
    fn is_prompt_management_model(&self, _: &str) -> bool {
        panic!("prompt lookup")
    }
    async fn factory(&self, _: PromptCalls<'_>, _: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from("unexpected prompt factory"))
    }
}

impl WrapperClock for Unused {
    fn now(&self) -> DateTime<FixedOffset> {
        panic!("wall clock")
    }
    fn monotonic(&self) -> Duration {
        panic!("timer")
    }
}

impl SyncBridge for Unused {
    fn block_on(
        &self,
        _: Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + '_>>,
    ) -> Result<SyncAnswer, RouterError> {
        Err(RouterError::from("unexpected sync bridge"))
    }
}

#[async_trait]
impl CallTarget for Unused {
    fn name(&self) -> &str {
        panic!("chat target")
    }
    async fn call(
        &self,
        _: RequestMap,
        _: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        Err(CallError::from(plain_error("unexpected chat call")))
    }
    async fn retry(
        &self,
        _: RequestMap,
        _: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        Err(CallError::from(plain_error("unexpected chat retry")))
    }
}

impl EndpointModels for Unused {
    fn rewrite(&self, _: &str, _: &str, _: &str, _: &RequestMap) -> String {
        panic!("endpoint rewrite")
    }
}

impl FallbackControls for Unused {
    fn controls(&self, _: &RequestMap) -> JsonObject {
        panic!("stream controls")
    }
}

impl RefusalChecks for Unused {
    fn raises(&self, _: &str, _: &str, _: &Json, _: &RequestMap) -> bool {
        panic!("refusal checks")
    }
}

#[async_trait]
impl MessagesCall for Unused {
    async fn call(&self, _: MessagesNativeCallInput) -> Result<MessagesCallAnswer, ErrorClass> {
        Err(plain_error("unexpected messages call"))
    }
}

#[async_trait]
impl MessagesEntry for Unused {
    async fn with_streaming_fallbacks(
        &self,
        _: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        Err(GenericError::from(plain_error("unexpected messages entry")))
    }
}
