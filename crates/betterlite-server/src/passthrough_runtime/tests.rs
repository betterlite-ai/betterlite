#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_bedrock::aws_endpoints::sts::StsClientKwargs;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::request_headers::Settings as HeaderSettings;
use betterlite_config::tls::Verification;
use betterlite_config::types::ProxyTrust;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::RecordInput;
use betterlite_core::openai_pricing::{
    CompletionCost as OpenAiCompletionCost, CompletionCostRequest as OpenAiCostRequest,
    CostedResponse,
};
use betterlite_core::openai_streaming_assembly::RelayTokenCounter;
use betterlite_core::relay::assemblyai::AssemblyAiSettings;
use betterlite_core::routes::CallType;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::fields::usage::Usage;
use betterlite_logging::logging_pre_post::env::{DebugSettings, GlobalFlags};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock,
};
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamLoggingJob;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_logging::passthrough_stream_logging::router::AnthropicFrameProbe;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::decisions::Json;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::response_events::{ReplyBody, ResponsesReply};
use betterlite_openai::videos::reply::VideoObject;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message as TokenMessage;
use betterlite_tokenizer::engine::Engine;
use betterlite_vertex::vertex_relay_metadata::types::{
    CompletionCost as VertexCompletionCost, CompletionCostRequest as VertexCostRequest,
    CompletionResponse, CustomLlmProvider,
};
use chrono::{DateTime, FixedOffset};
use http::{HeaderMap, Method, StatusCode};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;
use url::Url;
use uuid::Uuid;

use super::assembly::LITELLM_CALL_ID;
use super::cost::B068Costs;
use super::rates::SharedPrices;
use super::streams::MessageProbe;
use super::{PassThroughRuntime, RuntimeInputs};
use crate::config_override_support::environment::EnvironmentSnapshot;
use crate::cost_estimate_route::testing::service_from;
use crate::cost_service::CostService;
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::pass_through_logging::gemini_passthrough_logging::cost::{
    CostRequest, CostResponse, PassthroughCompletionCost,
};
use crate::pass_through_logging::provider_dispatch::branch::{ProviderBranch, branch_name};
use crate::pass_through_logging::provider_dispatch::error::ProviderLogError;
use crate::pass_through_logging::provider_dispatch::input::{
    PassThroughResponseBody, ProviderLogInput, UpstreamResponseView,
};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::pass_through_logging::success_completion::early_exit::AssemblyAiCall;
use crate::pass_through_logging::success_completion::exchange::{ExchangeBody, UpstreamExchange};
use crate::pass_through_logging::tinyfish::billing::RunSettings;
use crate::pass_through_logging::transcribe_logging::{TRANSCRIBE_PRICED_MODEL, TranscribeRates};
use crate::pass_through_logging::vertex_batch_logging::testing::logging_state;
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;
use crate::stream_usage_cost::{StreamCostCalculator, StreamCostRecorder};

const FIXED_SECOND: i64 = 1_700_000_000;
const STOP: &[u8] = b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const ERROR: &[u8] = b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n";
const DELTA: &[u8] = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\"}\n\n";
const USAGE: &[u8] = b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":3,\"output_tokens\":5}}\n\n";
const START: &[u8] = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg-1\",\"model\":\"gpt-4o\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n";

fn at(second: i64) -> DateTime<FixedOffset> {
    DateTime::from_timestamp(second, 0)
        .expect("the fixed second is valid")
        .fixed_offset()
}

fn fixed_unix_now() -> i64 {
    FIXED_SECOND
}

struct FixedPayload(AtomicUsize);

impl StandardPayloadBuilder for FixedPayload {
    fn build(
        &self,
        _state: &LoggingState,
        _response: &Json,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        self.0.fetch_add(1, Ordering::SeqCst);
        None
    }
}

struct FixedAssembler(AtomicUsize);

impl StreamAssembler for FixedAssembler {
    fn assemble(
        &self,
        _state: &LoggingState,
        _result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        self.0.fetch_add(1, Ordering::SeqCst);
        None
    }
}

struct FixedClock;

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        at(FIXED_SECOND)
    }
}

struct CountingBilling(AtomicUsize);

#[async_trait]
impl BillingTokenCounter for CountingBilling {
    async fn count_messages(&self, _model: &str, _messages: &[Json]) -> Result<usize, CountError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    async fn count_text(&self, _model: &str, _text: &str) -> Result<usize, CountError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
}

struct CountingRelay(AtomicUsize);

impl RelayTokenCounter for CountingRelay {
    fn count_messages(&self, _model: &str, _messages: &[TokenMessage]) -> Result<i64, CountError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    fn count_text(&self, _text: &str) -> Result<i64, CountError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    fn count_response_text(&self, _model: &str, _text: &str) -> Result<i64, CountError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
}

struct CountingUsage(AtomicUsize);

#[async_trait]
impl UsageTokenCounter for CountingUsage {
    async fn count_response_text(&self, _model: &str, _text: &str) -> Result<i64, CountError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    async fn count_text(&self, _text: &str) -> Result<i64, CountError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    async fn count_messages(
        &self,
        _model: &str,
        _messages: Option<&[TokenMessage]>,
    ) -> Result<i64, CountError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
}

struct CountingRecorder(AtomicUsize);

impl StreamCostRecorder for CountingRecorder {
    fn response_cost(&self, _log: &mut LoggingState, _input: RecordInput<'_>) -> Option<Decimal> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Some(Decimal::new(7, 3))
    }
}

struct CountingCalculator(AtomicUsize);

impl StreamCostCalculator for CountingCalculator {
    fn completion_cost(
        &self,
        _usage: &Usage,
        _model_name: &str,
        _service_tier: Option<&str>,
    ) -> Option<Decimal> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Some(Decimal::new(7, 3))
    }
}

// The three shapes a catalog row can take for the transcribe rate: absent, numeric and non-numeric.
#[derive(Clone, Copy)]
enum Rate {
    Missing,
    Number,
    Text,
}

// A lookup over whatever entry the case names, recording which key the runtime asked for.
struct StaticPrices {
    entry: Option<PriceRecord>,
    requested: Mutex<Vec<String>>,
}

impl StaticPrices {
    fn with_rate(rate: Rate) -> Self {
        let entry = match rate {
            Rate::Missing => None,
            Rate::Number => {
                let mut record = PriceRecord::new();
                record.insert(
                    "input_cost_per_second".to_owned(),
                    Scalar::Number(
                        serde_json::from_str::<serde_json::Number>("0.0002")
                            .expect("a finite rate"),
                    ),
                );
                Some(record)
            }
            Rate::Text => {
                let mut record = PriceRecord::new();
                record.insert(
                    "input_cost_per_second".to_owned(),
                    Scalar::Text("cheap".to_owned()),
                );
                Some(record)
            }
        };
        Self {
            entry,
            requested: Mutex::new(Vec::new()),
        }
    }
}

impl PriceLookup for StaticPrices {
    fn effective_model_info(&self, _model: &str, _provider: Option<&str>) -> Option<PriceRecord> {
        None
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.requested
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key.to_owned());
        self.entry.clone()
    }

    fn effective_priced_model(&self, _model: &str, _provider: Option<&str>) -> Option<PricedModel> {
        None
    }
}

#[derive(Default)]
struct RecordingDispatch(AtomicUsize);

#[async_trait]
impl StreamSuccessDispatch for RecordingDispatch {
    async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn http() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the HTTP client builds")
}

fn credential_router() -> PassthroughEndpointRouter {
    PassthroughEndpointRouter {
        deployments: Vec::new(),
        resolve_provider: Arc::new(|_model: &str, _provider: Option<&str>| None),
        credentials: CredentialSnapshot::default(),
        environment: Arc::new(EnvironmentSnapshot::default()),
        vertex_by_deployment_key: BTreeMap::new(),
        default_vertex_config: None,
    }
}

fn empty_logging_state() -> LoggingState {
    logging_state().expect("the fixture logging state builds")
}

fn logging_object() -> Arc<StreamLoggingObject> {
    Arc::new(StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging: empty_logging_state(),
            correlation: CorrelationContext::default(),
        })),
        dispatch: Arc::new(RecordingDispatch::default()),
    })
}

fn no_prices() -> Arc<dyn PriceLookup + Send + Sync> {
    Arc::new(StaticPrices {
        entry: None,
        requested: Mutex::new(Vec::new()),
    })
}

fn lookup(prices: &Arc<StaticPrices>) -> Arc<dyn PriceLookup + Send + Sync> {
    prices.clone()
}

fn sts_kwargs() -> StsClientKwargs {
    StsClientKwargs {
        verify: Verification::Enabled,
        endpoint_url: None,
        region_name: None,
    }
}

fn run_settings() -> RunSettings {
    RunSettings {
        api_base: "http://127.0.0.1:1".to_owned(),
        cost_per_step: Decimal::ONE,
    }
}

struct Fixtures {
    client: ProxiedClient,
    aws: AwsCredentialChain,
    catalog: Arc<ModelCatalog>,
    cost_service: CostService<ProviderFormulas>,
    engine: Engine,
    collected: CollectedCounter,
    payload_builder: Arc<dyn StandardPayloadBuilder>,
    assembler: Arc<dyn StreamAssembler>,
    success: Arc<OwnedSuccessHandler>,
    worker: Arc<LoggingWorker<StreamLoggingJob>>,
}

fn fixtures() -> Fixtures {
    let client = http();
    let aws = AwsCredentialChain::from_environment(
        BTreeMap::new(),
        &client,
        Arc::new(SecretLookup::environment_only()),
    )
    .expect("the credential chain builds");
    let mut bundled = BundledCatalog::default();
    let catalog: Arc<ModelCatalog> = bundled.get();
    let asset = (BundledCatalog::default().asset)().expect("the bundled catalog asset loads");
    let cost_service = service_from(&asset).expect("the cost service builds");
    let collected = CollectedCounter::bundled().expect("the bundled tokenizer loads");
    let engine = collected.engine.clone();
    let payload_builder: Arc<dyn StandardPayloadBuilder> =
        Arc::new(FixedPayload(AtomicUsize::new(0)));
    let assembler: Arc<dyn StreamAssembler> = Arc::new(FixedAssembler(AtomicUsize::new(0)));
    let success = Arc::new(OwnedSuccessHandler {
        registry: Arc::new(CallbackRegistry::new(64)),
        payload_builder: Arc::clone(&payload_builder),
        stream_assembler: Arc::clone(&assembler),
        clock: Arc::new(FixedClock),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: PrivacySettings::default(),
    });
    let worker =
        LoggingWorker::start(WorkerSettings::default()).expect("the logging worker starts");
    Fixtures {
        client,
        aws,
        catalog,
        cost_service,
        engine,
        collected,
        payload_builder,
        assembler,
        success,
        worker: Arc::new(worker),
    }
}

fn base() -> RuntimeInputs {
    let fixtures = fixtures();
    RuntimeInputs {
        prices: Arc::new(SharedPrices { inner: no_prices() }),
        cost_service: Arc::new(fixtures.cost_service),
        billing_counter: Arc::new(CountingBilling(AtomicUsize::new(0))),
        relay_counter: Arc::new(CountingRelay(AtomicUsize::new(0))),
        catalog: fixtures.catalog,
        payload_builder: Arc::clone(&fixtures.payload_builder),
        success: fixtures.success,
        stream_assembler: Arc::clone(&fixtures.assembler),
        worker: fixtures.worker,
        tasks: TaskTracker::new(),
        http: fixtures.client,
        clock: Arc::new(FixedClock),
        credentials: Arc::new(credential_router()),
        router_views: Arc::new(RouterViews {
            handle: Arc::new(RouterHandle::new(None)),
        }),
        aws: Arc::new(fixtures.aws),
        aws_sts: Arc::new(sts_kwargs()),
        tinyfish: run_settings(),
        fal_queue_base: None,
        cost_injection_enabled: true,
        request_headers: HeaderSettings::default(),
        validate_end_user_id_in_db: false,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds")),
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        identify: Uuid::new_v4,
        unix_now: fixed_unix_now,
        embedding_engine: fixtures.engine,
        gemini_counter: Some(fixtures.collected),
        usage_counter: Arc::new(CountingUsage(AtomicUsize::new(0))),
        stream_recorder: Arc::new(CountingRecorder(AtomicUsize::new(0))),
        stream_calculator: Arc::new(CountingCalculator(AtomicUsize::new(0))),
    }
}

fn inputs(prices: Arc<dyn PriceLookup + Send + Sync>) -> RuntimeInputs {
    RuntimeInputs {
        prices: Arc::new(SharedPrices { inner: prices }),
        ..base()
    }
}

fn assembled(prices: Arc<dyn PriceLookup + Send + Sync>) -> PassThroughRuntime {
    PassThroughRuntime::new(inputs(prices))
}

// One route and provider per branch, the same selectors B3606's table is keyed by.
fn branch_route(branch: ProviderBranch) -> (&'static str, Option<&'static str>) {
    match branch {
        ProviderBranch::Gemini => (
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:generateContent",
            Some("gemini"),
        ),
        ProviderBranch::Vertex => (
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/publishers/google/models/gemini:predict",
            None,
        ),
        ProviderBranch::Anthropic => ("https://api.anthropic.com/v1/messages", None),
        ProviderBranch::Cohere => ("https://api.cohere.ai/v2/chat", None),
        ProviderBranch::OpenAi => ("https://api.openai.com/v1/chat/completions", None),
        ProviderBranch::Cursor => ("https://api.cursor.com/v0/agents", None),
        ProviderBranch::ComprehendMedical => {
            ("https://example.invalid/request", Some("comprehendmedical"))
        }
        ProviderBranch::Tinyfish => ("https://example.invalid/run", Some("tinyfish")),
        ProviderBranch::AzureSpeech => (
            "https://eastus.api.cognitiveservices.azure.com/speech/recognition/conversation/cognitiveservices/v1",
            Some("azure_speech"),
        ),
        ProviderBranch::Transcribe => (
            "https://transcribe.us-east-1.amazonaws.com/",
            Some("transcribe"),
        ),
        ProviderBranch::Typesafe => ("https://example.invalid/request", Some("typesafe")),
        ProviderBranch::VertexAiLive => ("https://proxy.example/vertex_ai/live", None),
        ProviderBranch::DeepgramListen => ("https://api.deepgram.com/deepgram/v1/listen", None),
        ProviderBranch::FalAi => ("https://queue.fal.run/fal-ai/flux", Some("fal_ai")),
    }
}

// One representative response through the runtime's own handler table, so a fake branch cannot pass.
async fn dispatch_once(
    runtime: &PassThroughRuntime,
    branch: ProviderBranch,
) -> Result<(), ProviderLogError> {
    let (url_route, provider) = branch_route(branch);
    let object = logging_object();
    let mut call_log = empty_logging_state();
    let headers = HeaderMap::new();
    let request_url = Url::parse("https://example.invalid/").expect("a valid request URL");
    let body: JsonMap = serde_json::from_str("{\"model\":\"gpt-4o\"}").expect("a JSON object");
    let outcome = runtime
        .dispatcher
        .normalize_llm_passthrough_logging_payload(ProviderLogInput {
            logging_obj: object.as_ref(),
            response: UpstreamResponseView {
                status_code: StatusCode::OK,
                response_headers: &headers,
                body: UpstreamBodyText::Read("{\"model\":\"gpt-4o\"}".to_owned()),
            },
            request_method: "POST",
            request_url: &request_url,
            request_headers: &headers,
            call_log: &mut call_log,
            response_body: Some(PassThroughResponseBody::Object(body.clone())),
            request_body: &body,
            url_route,
            result: "",
            start_time: at(FIXED_SECOND),
            end_time: at(FIXED_SECOND),
            cache_hit: false,
            custom_llm_provider: provider,
            kwargs: PassThroughLoggingKwargs::default(),
        })
        .await;
    outcome.map(|_payload| ())
}

fn check_tinyfish_marker(runtime: &PassThroughRuntime) {
    let object = logging_object();
    runtime.logging_objects.register(&object);
    let tinyfish = &runtime.streaming.router.tinyfish;
    let run = b"data: {\"run_id\":\"run-1\"}\n\n";
    assert_eq!(
        tinyfish.run_id_from_sse_frames(run),
        Some("run-1".to_owned())
    );
    assert!(!tinyfish.sse_poller_spawned(object.as_ref()));
    tinyfish.start_sse_run_billing("run-1", object.as_ref(), at(FIXED_SECOND));
    assert!(
        tinyfish.sse_poller_spawned(object.as_ref()),
        "the stream-start scan and the end-of-stream check share one marker"
    );
}

fn check_cost_injection(
    runtime: &PassThroughRuntime,
    recorder: &CountingRecorder,
    calculator: &CountingCalculator,
) {
    let object = logging_object();
    let injected = runtime
        .streaming
        .cost_injection
        .inject(USAGE, "gpt-4o", object.as_ref());
    assert_eq!(recorder.0.load(Ordering::SeqCst), 1);
    assert_eq!(calculator.0.load(Ordering::SeqCst), 0);
    assert_ne!(injected, USAGE.to_vec());
    let text = String::from_utf8(injected).expect("the injected frame stays UTF-8");
    assert!(
        text.contains("\"cost\""),
        "the usage frame carries the computed cost: {text}"
    );
}

fn record_and_check_partial(runtime: &PassThroughRuntime) {
    let object = logging_object();
    let other = logging_object();
    let mut body = IndexMap::new();
    body.insert("model".to_owned(), Json::Text("gpt-4o".to_owned()));
    runtime.streaming.partial_usage.record_partial_usage(
        object.as_ref(),
        &Json::Object(body),
        &[START.to_vec(), USAGE.to_vec(), STOP.to_vec()],
    );
    object.edit(&mut |state| {
        assert!(
            state
                .model_call_details
                .contains_key("combined_usage_object")
        );
        assert!(state.model_call_details.contains_key("response_cost"));
    });
    other.edit(&mut |state| {
        assert!(
            !state.model_call_details.contains_key("response_cost"),
            "one request's retained usage never reaches another request's log"
        );
    });
}

#[rstest::rstest]
#[case::gemini(ProviderBranch::Gemini, "gemini")]
#[case::vertex(ProviderBranch::Vertex, "vertex")]
#[case::anthropic(ProviderBranch::Anthropic, "anthropic")]
#[case::cohere(ProviderBranch::Cohere, "cohere")]
#[case::openai(ProviderBranch::OpenAi, "openai")]
#[case::cursor(ProviderBranch::Cursor, "cursor")]
#[case::comprehend_medical(ProviderBranch::ComprehendMedical, "comprehend_medical")]
#[case::tinyfish(ProviderBranch::Tinyfish, "tinyfish")]
#[case::azure_speech(ProviderBranch::AzureSpeech, "azure_speech")]
#[case::transcribe(ProviderBranch::Transcribe, "transcribe")]
#[case::typesafe(ProviderBranch::Typesafe, "typesafe")]
#[case::vertex_ai_live(ProviderBranch::VertexAiLive, "vertex_ai_live")]
#[case::deepgram_listen(ProviderBranch::DeepgramListen, "deepgram_listen")]
#[case::fal_ai(ProviderBranch::FalAi, "fal_ai")]
#[tokio::test]
async fn runtime_provider_graph(#[case] branch: ProviderBranch, #[case] name: &str) {
    let runtime = assembled(no_prices());
    assert_eq!(branch_name(branch), name);
    assert!(
        runtime.passthrough.injected_log_dispatch.is_none(),
        "the runtime's logger is the production dispatcher, not a caller's injection"
    );
    assert!(Arc::ptr_eq(
        &runtime.completion.logger,
        &runtime.passthrough
    ));
    assert!(addr_eq(
        Arc::as_ptr(&runtime.completion.dispatcher),
        Arc::as_ptr(&runtime.dispatcher)
    ));
    assert!(Arc::ptr_eq(
        &runtime.streaming.router.providers,
        &runtime.chunk_handlers
    ));
    let binder: Arc<dyn ReservationBinder> = runtime.binder(None);
    assert_eq!(Arc::strong_count(&binder), 1);
    let outcome = dispatch_once(&runtime, branch).await;
    if branch == ProviderBranch::VertexAiLive {
        assert!(
            matches!(
                outcome,
                Err(ProviderLogError::NotBuilt {
                    branch: "vertex_ai_live"
                })
            ),
            "the live route reports the leaf B3643 builds later"
        );
    } else {
        assert!(
            !matches!(outcome, Err(ProviderLogError::NotBuilt { .. })),
            "the {name} branch reaches its production handler"
        );
    }
}

#[rstest::rstest]
#[case::missing_rate(Rate::Missing)]
#[case::configured_rate(Rate::Number)]
#[case::non_numeric_rate(Rate::Text)]
#[tokio::test]
async fn runtime_billing_graph(#[case] rate: Rate) {
    let prices = Arc::new(StaticPrices::with_rate(rate));
    let runtime = assembled(lookup(&prices));
    let expected = match rate {
        Rate::Number => Some(Decimal::new(2, 4)),
        Rate::Missing | Rate::Text => None,
    };
    assert_eq!(
        runtime.speech_rates.cost_per_second(),
        expected,
        "a missing or invalid row is None and a numeric row is its rate"
    );
    assert_eq!(
        *prices
            .requested
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        vec![TRANSCRIBE_PRICED_MODEL.to_owned()],
        "the rate port reads transcribe/StartTranscriptionJob's input_cost_per_second"
    );
    let early = &runtime.completion.early_exit;
    assert!(early.assemblyai.should_log_request(&Method::POST));
    assert!(!early.assemblyai.should_log_request(&Method::GET));
    assert_eq!(
        Arc::strong_count(&runtime.transcribe),
        2,
        "the early exit and the runtime share one Transcribe logger and its permits"
    );
    assert_eq!(
        Arc::strong_count(&runtime.speech_rates),
        2,
        "the one rate source feeds the delayed logger and the runtime's admission view"
    );
}

#[rstest::rstest]
#[case::stop(STOP, true, false)]
#[case::provider_error(ERROR, false, true)]
#[tokio::test]
async fn runtime_stream_graph(#[case] frames: &[u8], #[case] stopped: bool, #[case] errored: bool) {
    let mut inputs = inputs(no_prices());
    let recorder = Arc::new(CountingRecorder(AtomicUsize::new(0)));
    inputs.stream_recorder = recorder.clone();
    let calculator = Arc::new(CountingCalculator(AtomicUsize::new(0)));
    inputs.stream_calculator = calculator.clone();
    let runtime = PassThroughRuntime::new(inputs);
    let probe = MessageProbe;
    assert_eq!(probe.is_message_stop(frames), stopped);
    assert_eq!(probe.is_provider_error(frames), errored);
    assert!(!probe.is_message_stop(DELTA));
    check_tinyfish_marker(&runtime);
    check_cost_injection(&runtime, &recorder, &calculator);
    record_and_check_partial(&runtime);
}

#[rstest::rstest]
#[case::runtime_first(true)]
#[case::worker_first(false)]
#[tokio::test]
async fn runtime_lifetime(#[case] runtime_first: bool) {
    let inputs = inputs(no_prices());
    let worker = Arc::clone(&inputs.worker);
    let assembler = Arc::clone(&inputs.stream_assembler);
    let tasks = inputs.tasks.clone();
    let runtime = PassThroughRuntime::new(inputs);
    assert!(Arc::ptr_eq(&runtime.streaming.assembler, &assembler));
    assert!(
        addr_eq(Arc::as_ptr(&runtime.streaming.queue), Arc::as_ptr(&worker)),
        "the runtime hands out the one worker it was built with"
    );
    assert_eq!(Arc::strong_count(&worker), 2);
    let queue = Arc::clone(&runtime.streaming.queue);
    assert_eq!(Arc::strong_count(&queue), 3);
    runtime.tasks.close();
    assert!(
        tasks.is_closed(),
        "the runtime closes the server's own tracker"
    );
    if runtime_first {
        drop(runtime);
        assert_eq!(Arc::strong_count(&queue), 2);
        drop(worker);
    } else {
        drop(worker);
        assert_eq!(Arc::strong_count(&queue), 2);
        drop(runtime);
    }
    assert_eq!(Arc::strong_count(&queue), 1);
}

// B068's cost port over the bundled catalog, the same service the runtime prices a pass-through reply with.
fn costs() -> B068Costs {
    let asset = (BundledCatalog::default().asset)().expect("the bundled catalog asset loads");
    B068Costs {
        service: Arc::new(service_from(&asset).expect("the cost service builds")),
        counter: Arc::new(CountingBilling(AtomicUsize::new(0))),
    }
}

fn responses_reply(response: ReplyBody) -> ResponsesReply {
    ResponsesReply {
        response,
        headers: IndexMap::new(),
        additional_headers: IndexMap::new(),
    }
}

#[rstest::rstest]
#[case::typed(true)]
#[case::lax(false)]
fn a_responses_reply_with_tokens_is_priced(#[case] typed: bool) {
    let costs = costs();
    let text = r#"{"id":"resp-1","created_at":0,"output":[],"usage":{"input_tokens":1000,"output_tokens":500,"total_tokens":1500}}"#;
    let reply = if typed {
        let body: ResponsesApiResponse =
            serde_json::from_str(text).expect("the typed responses fixture decodes");
        responses_reply(ReplyBody::Typed(Box::new(body)))
    } else {
        let body: IndexMap<String, Json> =
            serde_json::from_str(text).expect("the lax responses fixture decodes");
        responses_reply(ReplyBody::Lax(body))
    };
    let request = OpenAiCostRequest {
        response: CostedResponse::Responses(&reply),
        model: "gpt-4o",
        custom_llm_provider: "openai",
        call_type: CallType::Responses,
    };
    let cost = OpenAiCompletionCost::completion_cost(&costs, &request)
        .expect("a Responses reply with usage prices");
    assert!(
        cost > Decimal::ZERO,
        "the reply's input and output tokens are charged, not an empty default: {cost}"
    );
}

fn video_request(video: &VideoObject) -> CostRequest<'_> {
    CostRequest {
        response: CostResponse::Video(video),
        model: "sora-2",
        custom_llm_provider: "openai",
        vertex_location: None,
        call_type: CallType::CreateVideo,
    }
}

#[test]
fn a_video_reply_with_a_duration_is_priced() {
    let costs = costs();
    let video: VideoObject = serde_json::from_str(
        r#"{"id":"video-1","object":"video","status":"completed","model":"sora-2","seconds":"4","usage":{"duration_seconds":4}}"#,
    )
    .expect("the video fixture decodes");
    let cost = PassthroughCompletionCost::completion_cost(&costs, &video_request(&video))
        .expect("a video reply with a duration prices");
    assert_eq!(
        cost,
        Decimal::new(4, 1),
        "four seconds at sora-2's 0.1 per second: {cost}"
    );
    let fallback: VideoObject = serde_json::from_str(
        r#"{"id":"video-2","object":"video","status":"completed","model":"sora-2","seconds":"4","usage":{"video_resolution":"720p"}}"#,
    )
    .expect("the fallback video fixture decodes");
    let fallback_cost =
        PassthroughCompletionCost::completion_cost(&costs, &video_request(&fallback))
            .expect("a video reply whose usage lacks a duration prices from its seconds");
    assert_eq!(
        fallback_cost,
        Decimal::new(4, 1),
        "duration_usage(video) supplies the four seconds: {fallback_cost}"
    );
}

// The OpenAI chat shape the payload builder prices: usage, model and provider come from the reply.
#[test]
fn a_chat_reply_with_tokens_is_priced_through_the_response_cost_service() {
    let body: Json = serde_json::from_str(
        r#"{"id":"chat-1","model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#,
    )
    .expect("the chat fixture decodes");
    let request = ResponseCostRequest {
        response: &body,
        model: "gpt-4o",
        custom_llm_provider: Some("openai"),
        custom_pricing: Some(false),
        router_model_id: None,
    };
    let cost =
        ResponseCostService::completion_cost(&costs(), &request).expect("a chat reply prices");
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}

// B3637's Gemini completion shape: the reply's usage read off its logged body.
#[test]
fn a_gemini_completion_reply_with_tokens_is_priced() {
    let body: Json = serde_json::from_str(
        r#"{"model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#,
    )
    .expect("the completion fixture decodes");
    let request = CostRequest {
        response: CostResponse::Completion(&body),
        model: "gpt-4o",
        custom_llm_provider: "openai",
        vertex_location: None,
        call_type: CallType::Completion,
    };
    let cost = PassthroughCompletionCost::completion_cost(&costs(), &request)
        .expect("a completion prices");
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}

// B3639's port over the same service: the reply's usage, model, provider and region price it.
#[test]
fn a_vertex_predict_reply_with_tokens_is_priced() {
    let response = CompletionResponse {
        id: None,
        model: None,
        usage: Some(CostUsage {
            prompt_tokens: 1000,
            completion_tokens: 500,
            total_tokens: 1500,
            prompt_details: None,
            completion_details: None,
            cache_read_tokens: None,
            numeric_extras: BTreeMap::new(),
        }),
    };
    let request = VertexCostRequest {
        response: &response,
        model: "gemini-3-flash-preview",
        custom_llm_provider: CustomLlmProvider::VertexAi,
        vertex_location: None,
    };
    let cost =
        VertexCompletionCost::completion_cost(&costs(), &request).expect("a predict reply prices");
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}

fn assembly_poll_deadline() -> i64 {
    let settings = AssemblyAiSettings::new();
    i64::from(settings.max_polling_attempts)
        * i64::try_from(settings.polling_interval.as_secs()).unwrap_or(i64::MAX)
}

static ASSEMBLY_CLOCK: AtomicI64 = AtomicI64::new(FIXED_SECOND);

fn assembly_now() -> i64 {
    ASSEMBLY_CLOCK.load(Ordering::SeqCst)
}

fn registered_object(call_id: &str) -> Arc<StreamLoggingObject> {
    let object = logging_object();
    object.edit(&mut |state| {
        state
            .model_call_details
            .insert(LITELLM_CALL_ID.to_owned(), Json::Text(call_id.to_owned()));
    });
    object
}

fn assembly_call<'call>(
    object: &Arc<StreamLoggingObject>,
    exchange: &'call UpstreamExchange,
    kwargs: &'call PassThroughLoggingKwargs,
) -> AssemblyAiCall<'call> {
    AssemblyAiCall {
        exchange,
        response_body: Json::Object(IndexMap::new()),
        logging_obj: Arc::clone(object),
        url_route: "https://api.assemblyai.com/v2/transcript",
        result: "",
        start_time: at(FIXED_SECOND),
        end_time: at(FIXED_SECOND),
        cache_hit: false,
        kwargs,
    }
}

#[tokio::test]
async fn a_failed_assemblyai_poll_releases_its_call() {
    let mut inputs = inputs(no_prices());
    inputs.unix_now = assembly_now;
    let runtime = PassThroughRuntime::new(inputs);
    let exchange = UpstreamExchange {
        status_code: 200,
        response_headers: HeaderMap::new(),
        request_method: Method::POST,
        request_url: Url::parse("https://api.assemblyai.com/v2/transcript")
            .expect("a valid transcript URL"),
        request_headers: HeaderMap::new(),
        body: ExchangeBody::NotRead,
    };
    let kwargs = PassThroughLoggingKwargs::default();
    let failed = registered_object("call-1");
    runtime
        .completion
        .early_exit
        .assemblyai
        .log(assembly_call(&failed, &exchange, &kwargs));
    runtime.tasks.close();
    runtime.tasks.wait().await;
    assert_eq!(
        runtime.assembly_calls.registered(),
        1,
        "a failed poll returns before its sink, so its entry waits for the sweep"
    );
    ASSEMBLY_CLOCK.store(FIXED_SECOND + assembly_poll_deadline(), Ordering::SeqCst);
    let next = registered_object("call-2");
    runtime
        .completion
        .early_exit
        .assemblyai
        .log(assembly_call(&next, &exchange, &kwargs));
    runtime.tasks.wait().await;
    assert!(
        runtime.assembly_calls.take("call-1").is_none(),
        "the next insert releases the entry the failed poll left behind"
    );
    assert_eq!(
        runtime.assembly_calls.registered(),
        1,
        "only the fresh call waits for its own delayed log"
    );
}
