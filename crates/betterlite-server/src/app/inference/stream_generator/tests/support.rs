use std::collections::BTreeMap;
use std::future::ready;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::cost::recording::PortFailure;
use betterlite_core::guardrails::streaming_rewrite::shapes::{
    RequestData, StreamItem as GuardItem,
};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::parked_stream::{
    ParkedArgs, ParkedAssembled, StreamCompletion,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::DateTime;
use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, ProxyCallback, pass_through,
};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::guardrails::proxy_stream_wrapper::env::ItemStream as GuardStream;
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, IteratorCall, SharedRequestData};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::ports::{
    ChunkCall, DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall,
};
use crate::proxy_logging::state::CallbackEntry;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::sse_data_generator::types::{
    CleanupOutcome, SseDataGenerator, StreamCleanup, StreamFailure, StreamSource,
};
use crate::state::ServerState;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(super) const ROUTER_CONFIG: &str = "model_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: sk-test\n";

pub(super) fn server_state(yaml: &str) -> ServerState {
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(yaml)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(3)).unwrap();
    let shared_state = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    ServerState::new(&config, Arc::new(executor), Arc::new(shared_state))
}

pub(super) fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

pub(super) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(super) fn chunk(kind: ChunkKind, body: &str, hidden: &str) -> StreamItem {
    StreamItem::Chunk(StreamChunk {
        body: object(body),
        kind,
        hidden: object(hidden),
    })
}

pub(super) fn request(text: &str) -> BTreeMap<String, JsonValue> {
    serde_json::from_str(text).unwrap()
}

// Every frame the generator writes for these items, as text
pub(super) async fn frames(
    generator: &SseDataGenerator<UserAPIKeyAuth>,
    items: Vec<Result<StreamItem, StreamFailure>>,
    request_data: BTreeMap<String, JsonValue>,
    responses_stream_errors: bool,
) -> Vec<String> {
    let input = GeneratorInput {
        response: StreamSource {
            items: Box::pin(stream::iter(items)),
            hidden: IndexMap::new(),
            snapshot: None,
        },
        key: caller(),
        request_data,
        request: None,
        responses_stream_errors,
    };
    generator
        .generate(input)
        .map(|frame| String::from_utf8(frame.unwrap().to_vec()).unwrap())
        .collect()
        .await
}

// The JSON a data frame carries
pub(super) fn frame_body(frame: &str) -> JsonObject {
    let body = frame.strip_prefix("data: ").unwrap().trim_end();
    object(body)
}

// A listed callback with the given overrides; its iterator hook keeps every item the guardrails see
pub(super) struct Probe {
    pub(super) overrides: HookOverrides,
    pub(super) seen: Arc<Mutex<Vec<GuardItem>>>,
}

#[async_trait]
impl ProxyCallback for Probe {
    fn overrides(&self) -> HookOverrides {
        self.overrides
    }

    // only the live hooks service runs this; the chunk comes back carrying the text it was given
    async fn streaming_chunk(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        response: &str,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let mut body = JsonMap::new();
        body.insert(
            "streamed".to_owned(),
            JsonValue::String(response.to_owned()),
        );
        Ok(Some(JsonValue::Object(body)))
    }

    fn class_name(&self) -> &'static str {
        "Probe"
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

    fn iterator_hook<'stream>(
        &'stream self,
        source: GuardStream<'stream>,
        _call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        let seen = Arc::clone(&self.seen);
        pass_through(Box::pin(source.inspect(move |item| {
            if let Ok(entered) = item {
                seen.lock().unwrap().push(entered.clone());
            }
        })))
    }
}

pub(super) fn list_callback(
    state: &ServerState,
    overrides: HookOverrides,
) -> Arc<Mutex<Vec<GuardItem>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let callback: Arc<dyn ProxyCallback> = Arc::new(Probe {
        overrides,
        seen: Arc::clone(&seen),
    });
    state
        .shared
        .proxy_logging
        .callbacks
        .write()
        .unwrap()
        .push(CallbackEntry::Built(callback));
    seen
}

// What the per-chunk hook got for one chunk
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChunkSeen {
    pub(super) str_so_far: Option<String>,
    pub(super) per_chunk: bool,
    pub(super) model: Option<JsonValue>,
}

// What the failure hook got: the exception, and its map after it popped the logging object
#[derive(Clone)]
pub(super) struct FailureSeen {
    pub(super) error: ProxyHookError,
    pub(super) data: JsonMap,
}

// A hooks service whose per-chunk hook marks each chunk edited, or raises chunk_error, and whose failure hook answers a replacement
#[derive(Default)]
pub(super) struct RecordingHooks {
    pub(super) chunks: Mutex<Vec<ChunkSeen>>,
    pub(super) failures: Mutex<Vec<FailureSeen>>,
    pub(super) chunk_error: Option<ProxyHookError>,
}

impl ProxyHooks for RecordingHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(ready(Ok(call.data)))
    }

    fn during_call_hook<'call>(
        &'call self,
        _call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(ready(Ok(())))
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        Box::pin(ready(Ok(call.response)))
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        let FailureHookInput {
            request_data,
            error,
            ..
        } = input;
        request_data.remove("litellm_logging_obj");
        self.failures.lock().unwrap().push(FailureSeen {
            error: error.clone(),
            data: request_data.clone(),
        });
        let replacement = HttpException {
            status: 418,
            detail: "replaced".to_owned(),
        };
        Box::pin(ready(Some(replacement)))
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(ready(BTreeMap::new()))
    }

    fn post_call_streaming_hook<'call>(
        &'call self,
        call: ChunkCall<'call>,
    ) -> BoxFuture<'call, Result<StreamItem, ProxyHookError>> {
        self.chunks.lock().unwrap().push(ChunkSeen {
            str_so_far: call.chunk.str_so_far.map(str::to_owned),
            per_chunk: call.capabilities.needs_per_chunk_hook,
            model: call.chunk.data.get("model").cloned(),
        });
        if let Some(error) = &self.chunk_error {
            return Box::pin(ready(Err(error.clone())));
        }
        let mut response = call.chunk.response;
        if let StreamItem::Chunk(edited) = &mut response {
            edited.body.insert("edited".to_owned(), Json::Bool(true));
        }
        Box::pin(ready(Ok(response)))
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

#[derive(Default)]
pub(super) struct RecordedCleanup {
    pub(super) request_data: Mutex<Vec<JsonObject>>,
}

impl StreamCleanup<UserAPIKeyAuth> for RecordedCleanup {
    fn finalize(&self, outcome: CleanupOutcome<UserAPIKeyAuth>) {
        self.request_data.lock().unwrap().push(outcome.request_data);
    }
}

// The deferred success logging a post-call guardrail arms, counting each run
pub(super) struct CountedCompletion(pub(super) Arc<AtomicUsize>);

impl StreamCompletion for CountedCompletion {
    fn complete(&self, _args: ParkedArgs) -> StreamWork {
        let runs = Arc::clone(&self.0);
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
        })
    }
}

struct FreeCost;

impl ResponseCostService for FreeCost {
    fn completion_cost(&self, _request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        Ok(Decimal::ZERO)
    }
}

// A request whose deferred stream logging is armed and has its assembled response parked
pub(super) fn armed_parking(runs: &Arc<AtomicUsize>) -> Arc<RequestParking> {
    let mut state = logging_state();
    state.parked.on_complete = Some(Arc::new(CountedCompletion(Arc::clone(runs))));
    state.parked.assembled = Some(ParkedAssembled {
        response: Json::Null,
        cache_hit: None,
    });
    Arc::new(RequestParking {
        state: Arc::new(Mutex::new(state)),
        parked_job: Mutex::new(None),
        costs: Arc::new(FreeCost),
        request_data: SharedRequestData(Arc::new(Mutex::new(RequestData::new()))),
        tasks: TaskTracker::new(),
    })
}

fn logging_state() -> LoggingState {
    let init = LoggingInit {
        model: "gpt-4o".to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").unwrap(),
        litellm_call_id: "call-stream".to_owned(),
        function_id: "function-stream".to_owned(),
        messages: None,
        stream: Some(true),
        litellm_trace_id: Some("trace-stream".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut context = CorrelationContext::default();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(16).unwrap(),
        || "trace-generated".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

pub(super) async fn drained(parking: &RequestParking) {
    parking.tasks.close();
    parking.tasks.wait().await;
}
