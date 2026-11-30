use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::{RouteCatalog, RouteEntry};
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall,
};
use betterlite_guardrails::unified_dispatch::emit::StreamHttpError;
use betterlite_guardrails::unified_dispatch::registry::{TranslationEntry, TranslationRegistry};
use betterlite_logging::fields::response::ServedTexts;
use betterlite_logging::passthrough_stream_lifecycle::ports::{StreamJobKind, StreamLoggingJob};
use betterlite_models::decisions::Json;
use betterlite_policy::pipeline::{
    GuardrailPipeline, PipelineAction, PipelineExecutionResult, PipelineMode,
};
use betterlite_policy::response_retrieval::PolicyPipelines;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;

use crate::guardrail_message_scope::exception::GuardrailCallback;
use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_executor::error::PipelineExecError;
use crate::guardrails::pipeline_executor::executor::ExecuteSteps;
use crate::guardrails::proxy_stream_wrapper::chain::ProxyStreamWrapper;
use crate::guardrails::proxy_stream_wrapper::enrichment::{UpstreamBoundary, enrich_stream};
use crate::guardrails::proxy_stream_wrapper::env::{
    CallbackSet, GuardrailFacts, HookStream, ItemStream, IteratorCall, IteratorEntry,
    PipelineRunner, PipelineSource, PipelineStop, SharedRequestData, StreamingCallback,
};
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, UpstreamError};
use crate::guardrails::proxy_stream_wrapper::pipeline_gate::{GateParams, gate_with_pipelines};
use crate::guardrails::proxy_stream_wrapper::serve_log::ParkedStreamLogging;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;

pub(crate) fn text(value: &str) -> StreamItem {
    StreamItem::Json(GuardrailValue::Text(value.to_owned()))
}

pub(crate) fn chunk(value: &str) -> StreamItem {
    let delta = BTreeMap::from([(
        String::from("content"),
        GuardrailValue::Text(value.to_owned()),
    )]);
    let choice = BTreeMap::from([
        (String::from("index"), GuardrailValue::SignedInteger(0)),
        (String::from("delta"), GuardrailValue::Object(delta)),
        (String::from("finish_reason"), GuardrailValue::Null),
    ]);
    StreamItem::Json(GuardrailValue::Object(BTreeMap::from([
        (
            String::from("object"),
            GuardrailValue::Text(String::from("chat.completion.chunk")),
        ),
        (
            String::from("choices"),
            GuardrailValue::Array(vec![GuardrailValue::Object(choice)]),
        ),
    ])))
}

pub(crate) fn source(items: Vec<StreamItem>) -> Vec<Result<StreamItem, UpstreamError>> {
    items.into_iter().map(Ok).collect()
}

pub(crate) fn upstream(message: &str) -> StreamWrapError {
    StreamWrapError::from(UpstreamError {
        message: message.to_owned(),
    })
}

pub(crate) fn rendered(items: &[Result<StreamItem, StreamWrapError>]) -> Vec<String> {
    items
        .iter()
        .map(|item| match item {
            Ok(StreamItem::Json(GuardrailValue::Text(value))) => value.clone(),
            Ok(StreamItem::Json(value)) => format!("json {value:?}"),
            Ok(StreamItem::Bytes(bytes)) => String::from_utf8(bytes.clone()).unwrap(),
            Err(error) => format!("error: {error}"),
        })
        .collect()
}

pub(crate) fn chat_completion() -> Json {
    let mut fields = IndexMap::new();
    fields.insert(
        String::from("object"),
        Json::Text(String::from("chat.completion")),
    );
    Json::Object(fields)
}

#[derive(Default)]
pub(crate) struct FakeLogging {
    state: Mutex<Logged>,
}

#[derive(Default)]
struct Logged {
    served: Vec<Option<ServedTexts>>,
    scheduled: usize,
    assembled_for_failure: Vec<Json>,
    parked: Option<Json>,
    deferred: bool,
}

impl FakeLogging {
    pub(crate) fn with_assembled(assembled: Json) -> Self {
        Self::parked(Some(assembled))
    }

    pub(crate) fn with_deferred() -> Self {
        Self::parked(Some(Json::Null))
    }

    fn parked(parked: Option<Json>) -> Self {
        Self {
            state: Mutex::new(Logged {
                served: Vec::new(),
                scheduled: 0,
                assembled_for_failure: Vec::new(),
                parked,
                deferred: true,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Logged> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn served(&self) -> Vec<Option<ServedTexts>> {
        self.lock().served.clone()
    }

    pub(crate) fn scheduled(&self) -> usize {
        self.lock().scheduled
    }

    pub(crate) fn assembled_for_failure(&self) -> Vec<Json> {
        self.lock().assembled_for_failure.clone()
    }

    pub(crate) fn deferred_present(&self) -> bool {
        let state = self.lock();
        state.parked.is_some() && state.deferred
    }
}

impl ParkedStreamLogging for FakeLogging {
    fn record_served_texts(&self, texts: Option<ServedTexts>) {
        self.lock().served.push(texts);
    }

    fn parked_assembled(&self) -> Option<Json> {
        self.lock().parked.clone()
    }

    fn take_deferred(&self) -> Option<StreamLoggingJob> {
        let mut state = self.lock();
        if state.parked.is_none() || !state.deferred {
            return None;
        }
        state.parked = None;
        state.deferred = false;
        Some(StreamLoggingJob {
            kind: StreamJobKind::Success,
            work: Box::pin(ready(())),
        })
    }

    fn clear_deferred(&self) {
        let mut state = self.lock();
        state.parked = None;
        state.deferred = false;
    }

    fn schedule_deferred(&self, _job: StreamLoggingJob) {
        self.lock().scheduled += 1;
    }

    fn record_assembled_for_failure(&self, assembled: &Json) {
        self.lock().assembled_for_failure.push(assembled.clone());
    }
}

#[derive(Clone)]
pub(crate) enum HookScript {
    Pass,
    Tag(&'static str),
    Fail(GuardrailFailure),
    FailAfterFirst(GuardrailFailure),
    FailProxy(ProxyHookError),
    FailHttp(StreamHttpError),
    BlockChunks(Vec<Vec<u8>>),
}

#[derive(Clone)]
pub(crate) struct HookCall {
    pub(crate) unified: bool,
    pub(crate) buffer: Option<bool>,
    pub(crate) data: RequestData,
}

pub(crate) struct FakeCallback {
    name: Option<String>,
    run: Result<bool, GuardrailSelectionError>,
    facts: Option<GuardrailFacts>,
    event_hook: Option<GuardrailValue>,
    script: HookScript,
    write: Option<(String, GuardrailValue)>,
    hook_calls: Mutex<Vec<HookCall>>,
    run_checks: Mutex<usize>,
}

impl Default for FakeCallback {
    fn default() -> Self {
        Self {
            name: None,
            run: Ok(true),
            facts: None,
            event_hook: None,
            script: HookScript::Pass,
            write: None,
            hook_calls: Mutex::new(Vec::new()),
            run_checks: Mutex::new(0),
        }
    }
}

impl FakeCallback {
    pub(crate) fn guardrail(name: &str) -> Self {
        Self::default().named(name)
    }

    pub(crate) fn logger() -> Self {
        Self::default()
    }

    pub(crate) fn named(mut self, name: &str) -> Self {
        self.name = Some(String::from(name));
        self
    }

    pub(crate) fn run(mut self, run: bool) -> Self {
        self.run = Ok(run);
        self
    }

    pub(crate) fn run_error(mut self) -> Self {
        self.run = Err(GuardrailSelectionError::TagMode {
            guardrail_name: self.name.clone(),
        });
        self
    }

    pub(crate) fn facts(mut self, facts: GuardrailFacts) -> Self {
        self.facts = Some(facts);
        self
    }

    pub(crate) fn with_mode(mut self, mode: &str) -> Self {
        self.event_hook = Some(GuardrailValue::Text(mode.to_owned()));
        self
    }

    pub(crate) fn script(mut self, script: HookScript) -> Self {
        self.script = script;
        self
    }

    pub(crate) fn writing(mut self, key: &str, value: GuardrailValue) -> Self {
        self.write = Some((key.to_owned(), value));
        self
    }

    pub(crate) fn hook_calls(&self) -> Vec<HookCall> {
        self.hook_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn run_checks(&self) -> usize {
        *self
            .run_checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn record_call(&self, unified: bool, buffer: Option<bool>, request_data: &mut RequestData) {
        let call = HookCall {
            unified,
            buffer,
            data: request_data.clone(),
        };
        self.hook_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
        if let Some((key, value)) = &self.write {
            request_data.insert(key.clone(), value.clone());
        }
    }

    fn hook<'stream>(&self, source: ItemStream<'stream>) -> HookStream<'stream> {
        match self.script.clone() {
            HookScript::Pass => pass_hook(source),
            HookScript::Tag(marker) => tag_hook(source, marker),
            HookScript::Fail(failure) => fail_hook(failure),
            HookScript::FailAfterFirst(failure) => fail_after_first_hook(source, failure),
            HookScript::FailProxy(error) => wrap_failure_hook(StreamWrapError::from(error)),
            HookScript::FailHttp(error) => wrap_failure_hook(StreamWrapError::from(error)),
            HookScript::BlockChunks(frames) => block_hook(frames),
        }
    }
}

fn pass_hook<'stream>(source: ItemStream<'stream>) -> HookStream<'stream> {
    Box::pin(source.map(|item| item.map(StreamOutput::Item).map_err(source_error)))
}

fn tag_hook<'stream>(source: ItemStream<'stream>, marker: &'static str) -> HookStream<'stream> {
    Box::pin(source.map(move |result| {
        result
            .map(|item| StreamOutput::Item(tagged_item(item, marker)))
            .map_err(source_error)
    }))
}

fn tagged_item(item: StreamItem, marker: &str) -> StreamItem {
    match item {
        StreamItem::Json(GuardrailValue::Text(value)) => {
            StreamItem::Json(GuardrailValue::Text(format!("{value}{marker}")))
        }
        StreamItem::Json(value) => StreamItem::Json(value),
        StreamItem::Bytes(bytes) => StreamItem::Bytes(bytes),
    }
}

fn fail_hook(failure: GuardrailFailure) -> HookStream<'static> {
    Box::pin(async_stream::stream! {
        yield Err(StreamHookError::Loop(StreamLoopError::Guardrail {
            source: failure,
        }));
    })
}

fn fail_after_first_hook<'stream>(
    source: ItemStream<'stream>,
    failure: GuardrailFailure,
) -> HookStream<'stream> {
    let first = source.map(|item| item.map(StreamOutput::Item).map_err(source_error));
    let terminal = stream::once(ready(Err(StreamHookError::Loop(
        StreamLoopError::Guardrail { source: failure },
    ))));
    Box::pin(first.chain(terminal))
}

fn wrap_failure_hook(error: StreamWrapError) -> HookStream<'static> {
    Box::pin(async_stream::stream! {
        yield Err(StreamHookError::Loop(StreamLoopError::Source {
            source: error,
        }));
    })
}

fn block_hook(frames: Vec<Vec<u8>>) -> HookStream<'static> {
    Box::pin(async_stream::stream! {
        yield Ok(StreamOutput::BlockChunks(frames));
    })
}

fn source_error(error: StreamWrapError) -> StreamHookError<StreamWrapError> {
    StreamHookError::Loop(StreamLoopError::Source { source: error })
}

impl StreamingCallback for FakeCallback {
    fn guardrail_name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn should_run_post_call(
        &self,
        _request_data: &RequestData,
    ) -> Result<bool, GuardrailSelectionError> {
        *self
            .run_checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        self.run.clone()
    }

    fn facts(&self) -> Option<GuardrailFacts> {
        self.facts
    }

    fn error_context(&self) -> GuardrailCallback {
        GuardrailCallback {
            guardrail_name: self.name.clone(),
            event_hook: self.event_hook.clone(),
        }
    }

    fn iterator_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        let unified = matches!(call.kind, IteratorKind::ApplyGuardrail);
        let buffer = unified.then_some(call.buffer_until_moderated_default);
        self.record_call(unified, buffer, call.request_data);
        self.hook(source)
    }
}

pub(crate) struct FakeCallbacks {
    entries: Vec<(Arc<FakeCallback>, IteratorKind)>,
}

impl FakeCallbacks {
    pub(crate) fn new(entries: Vec<(Arc<FakeCallback>, IteratorKind)>) -> Self {
        Self { entries }
    }
}

impl CallbackSet for FakeCallbacks {
    fn iterator_overrides(&self) -> Vec<IteratorEntry> {
        self.entries
            .iter()
            .map(|(callback, kind)| {
                let callback: Arc<dyn StreamingCallback> = Arc::<FakeCallback>::clone(callback);
                IteratorEntry {
                    callback,
                    kind: *kind,
                }
            })
            .collect()
    }
}

#[derive(Clone)]
pub(crate) struct BlockCall {
    pub(crate) stream_started: bool,
    pub(crate) sent: usize,
    pub(crate) original: Option<GuardrailValue>,
}

pub(crate) struct FakeTranslation {
    writable: bool,
    blocks: Mutex<Vec<BlockCall>>,
}

impl FakeTranslation {
    pub(crate) fn writable() -> Self {
        Self {
            writable: true,
            blocks: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn refusing() -> Self {
        Self {
            writable: false,
            ..Self::writable()
        }
    }

    pub(crate) fn blocks(&self) -> Vec<BlockCall> {
        self.blocks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl BaseTranslation for FakeTranslation {
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;

    fn process_input_messages<G>(
        &self,
        _data: &mut BTreeMap<String, GuardrailValue>,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut Self::LogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Ok(()))
    }

    async fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, Self::LogTarget>,
    ) -> Result<GuardrailValue, Self::Failure>
    where
        G: GuardrailContract + Send + Sync,
    {
        Ok(response)
    }

    fn build_block_sse_chunks(
        &self,
        failure: &Self::Failure,
        stream_started: bool,
        responses_so_far: Option<&[StreamItem]>,
    ) -> Option<Vec<Vec<u8>>> {
        if !self.writable {
            return None;
        }
        let original = match failure {
            GuardrailFailure::ModifyResponse(details) => details.original_response.clone(),
            GuardrailFailure::GuardrailRaised { .. }
            | GuardrailFailure::BlockedPii { .. }
            | GuardrailFailure::SensitiveDataRoute(_)
            | GuardrailFailure::Http { .. }
            | GuardrailFailure::HttpObject { .. }
            | GuardrailFailure::Undeliverable(_)
            | GuardrailFailure::Other(_) => None,
        };
        self.blocks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(BlockCall {
                stream_started,
                sent: responses_so_far.map_or(0, <[StreamItem]>::len),
                original,
            });
        Some(vec![Vec::from("blocked")])
    }
}

#[derive(Clone)]
pub(crate) struct RunCall {
    pub(crate) mode: PipelineMode,
    pub(crate) call_type: String,
    pub(crate) policy: String,
    pub(crate) chunks: Option<Vec<StreamItem>>,
    pub(crate) translated: bool,
    pub(crate) data: RequestData,
}

pub(crate) enum RunnerAnswer {
    Allow {
        append: Option<StreamItem>,
        write: Option<(String, GuardrailValue)>,
    },
    Error,
}

impl RunnerAnswer {
    pub(crate) fn allow() -> Self {
        Self::Allow {
            append: None,
            write: None,
        }
    }

    pub(crate) fn appending(item: StreamItem) -> Self {
        Self::Allow {
            append: Some(item),
            write: None,
        }
    }

    pub(crate) fn writing(key: &str, value: GuardrailValue) -> Self {
        Self::Allow {
            append: None,
            write: Some((key.to_owned(), value)),
        }
    }
}

#[derive(Default)]
pub(crate) struct FakeRunner {
    answers: Mutex<VecDeque<RunnerAnswer>>,
    calls: Mutex<Vec<RunCall>>,
}

impl FakeRunner {
    pub(crate) fn push_answer(&self, answer: RunnerAnswer) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(answer);
    }

    pub(crate) fn calls(&self) -> Vec<RunCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, request: &ExecuteSteps<'_, FakeTranslation>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RunCall {
                mode: request.mode,
                call_type: request.call_type.to_owned(),
                policy: request.policy_name.to_owned(),
                chunks: request
                    .streaming_chunks
                    .as_ref()
                    .map(|chunks| chunks.to_vec()),
                translated: request.endpoint_translation.is_some(),
                data: request.data.clone(),
            });
    }
}

fn allowed_result() -> PipelineExecutionResult {
    PipelineExecutionResult {
        terminal_action: PipelineAction::Allow,
        step_results: Vec::new(),
        modified_data: None,
        error_message: None,
        modify_response_message: None,
        original_exception: None,
    }
}

impl PipelineRunner<FakeTranslation> for FakeRunner {
    fn execute_steps<'call>(
        &'call self,
        mut request: ExecuteSteps<'call, FakeTranslation>,
    ) -> impl Future<Output = Result<PipelineExecutionResult, PipelineExecError>> + Send + 'call
    {
        self.record(&request);
        let answer = self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(RunnerAnswer::allow);
        match answer {
            RunnerAnswer::Allow { append, write } => {
                if let Some(item) = append
                    && let Some(chunks) = request.streaming_chunks.as_mut()
                {
                    chunks.push(item);
                }
                if let Some((key, value)) = write {
                    request.data.insert(key, value);
                }
                ready(Ok(allowed_result()))
            }
            RunnerAnswer::Error => ready(Err(PipelineExecError::MetadataNotObject)),
        }
    }
}

#[derive(Clone)]
pub(crate) struct HandleCall {
    pub(crate) policy: String,
    pub(crate) original: Vec<StreamItem>,
    pub(crate) data: RequestData,
}

#[derive(Default)]
pub(crate) struct FakePipelines {
    pub(crate) pipelines: PolicyPipelines,
    pub(crate) gated: BTreeSet<String>,
    stops: Mutex<VecDeque<Option<PipelineStop>>>,
    handles: Mutex<Vec<HandleCall>>,
    merges: Mutex<usize>,
}

impl FakePipelines {
    pub(crate) fn push_stop(&self, stop: Option<PipelineStop>) {
        self.stops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(stop);
    }

    pub(crate) fn handles(&self) -> Vec<HandleCall> {
        self.handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn merges(&self) -> usize {
        *self.merges.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PipelineSource for FakePipelines {
    fn streamable_post_call_pipelines(
        &self,
        _request_data: &RequestData,
        _user_api_key_dict: &UserApiKey,
    ) -> PolicyPipelines {
        self.pipelines.clone()
    }

    fn gated_names(&self, _pipelines: &PolicyPipelines) -> BTreeSet<String> {
        self.gated.clone()
    }

    fn merge_model_level_guardrails(&self, request_data: &mut RequestData) {
        *self.merges.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        request_data.insert(String::from("model_level"), GuardrailValue::Boolean(true));
    }

    fn handle_pipeline_result(
        &self,
        _result: PipelineExecutionResult,
        request_data: &mut RequestData,
        policy_name: &str,
        original_response: &[StreamItem],
    ) -> Option<PipelineStop> {
        self.handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(HandleCall {
                policy: policy_name.to_owned(),
                original: original_response.to_vec(),
                data: request_data.clone(),
            });
        self.stops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .flatten()
    }
}

pub(crate) struct Enriched {
    pub(crate) items: Vec<Result<StreamItem, StreamWrapError>>,
    pub(crate) request_data: RequestData,
}

pub(crate) async fn enrich(
    callback: &FakeCallback,
    incoming: Vec<Result<StreamItem, StreamWrapError>>,
) -> Enriched {
    let boundary = UpstreamBoundary::default();
    let shared = SharedRequestData(Arc::new(Mutex::new(RequestData::new())));
    let mut data = RequestData::new();
    let api_key = UserApiKey::new();
    let upstream = boundary.wrap(Box::pin(stream::iter(incoming)));
    let call = IteratorCall {
        user_api_key_dict: &api_key,
        request_data: &mut data,
        kind: IteratorKind::Override,
        buffer_until_moderated_default: false,
    };
    let hooked = callback.iterator_hook(upstream, call);
    let items = enrich_stream(
        callback,
        hooked,
        &boundary,
        SharedRequestData::clone(&shared),
    )
    .collect()
    .await;
    Enriched {
        items,
        request_data: shared
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    }
}

pub(crate) struct Outcome {
    pub(crate) items: Vec<Result<StreamItem, StreamWrapError>>,
    pub(crate) request_data: RequestData,
}

pub(crate) struct Harness {
    pub(crate) callbacks: FakeCallbacks,
    pub(crate) pipelines: FakePipelines,
    pub(crate) runner: FakeRunner,
    pub(crate) registry: TranslationRegistry<FakeTranslation>,
    pub(crate) routes: RouteCatalog,
    pub(crate) principal: Principal,
    pub(crate) logging: FakeLogging,
    pub(crate) api_key: UserApiKey,
    pub(crate) request_data: RequestData,
}

fn route(path: &str, call_type: CallType) -> RouteEntry {
    RouteEntry {
        route: path.to_owned(),
        call_types: vec![call_type],
    }
}

fn entry(call_type: CallType, chat_completions: bool) -> TranslationEntry<FakeTranslation> {
    TranslationEntry {
        call_type,
        translation: FakeTranslation::writable(),
        chat_completions,
    }
}

fn registry() -> TranslationRegistry<FakeTranslation> {
    TranslationRegistry {
        entries: vec![
            entry(CallType::Completion, true),
            entry(CallType::AnthropicMessages, false),
            entry(CallType::SendMessage, false),
            entry(CallType::Embedding, false),
        ],
    }
}

fn routes_catalog() -> RouteCatalog {
    RouteCatalog {
        source: String::new(),
        call_types: Vec::new(),
        routes: vec![
            route("/chat", CallType::Completion),
            route("/v1/messages", CallType::AnthropicMessages),
            route("/a2a", CallType::SendMessage),
            route("/embed", CallType::Embedding),
            RouteEntry {
                route: String::from("/both"),
                call_types: vec![CallType::Completion, CallType::AnthropicMessages],
            },
            RouteEntry {
                route: String::from("/empty"),
                call_types: Vec::new(),
            },
        ],
    }
}

fn caller() -> Principal {
    serde_json::from_str(r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#)
        .unwrap()
}

impl Harness {
    pub(crate) fn new() -> Self {
        let callbacks = FakeCallbacks::new(Vec::new());
        let pipelines = FakePipelines::default();
        let runner = FakeRunner::default();
        let translations = registry();
        let routes = routes_catalog();
        let principal = caller();
        let api_key = UserApiKey::from([(
            String::from("user_id"),
            GuardrailValue::Text(String::from("u")),
        )]);
        Self {
            callbacks,
            pipelines,
            runner,
            registry: translations,
            routes,
            principal,
            logging: FakeLogging::default(),
            api_key,
            request_data: BTreeMap::new(),
        }
    }

    pub(crate) fn callbacks(mut self, entries: Vec<(Arc<FakeCallback>, IteratorKind)>) -> Self {
        self.callbacks = FakeCallbacks::new(entries);
        self
    }

    pub(crate) fn pipelines(mut self, pipelines: PolicyPipelines) -> Self {
        self.pipelines.pipelines = pipelines;
        self
    }

    pub(crate) fn gated(mut self, names: &[&str]) -> Self {
        self.pipelines.gated = names.iter().map(|name| (*name).to_owned()).collect();
        self
    }

    pub(crate) fn stop(self, stop: Option<PipelineStop>) -> Self {
        self.pipelines.push_stop(stop);
        self
    }

    pub(crate) fn answer(self, answer: RunnerAnswer) -> Self {
        self.runner.push_answer(answer);
        self
    }

    pub(crate) fn logging(mut self, logging: FakeLogging) -> Self {
        self.logging = logging;
        self
    }

    pub(crate) fn request_data(mut self, request_data: RequestData) -> Self {
        self.request_data = request_data;
        self
    }

    pub(crate) fn refusing_blocks(mut self) -> Self {
        for entry in &mut self.registry.entries {
            entry.translation = FakeTranslation::refusing();
        }
        self
    }

    pub(crate) fn wrapper<'harness>(
        &'harness self,
        route: Option<&'harness str>,
    ) -> ProxyStreamWrapper<'harness, FakeTranslation, FakeRunner> {
        ProxyStreamWrapper {
            callbacks: &self.callbacks,
            pipelines: &self.pipelines,
            runner: &self.runner,
            registry: &self.registry,
            routes: &self.routes,
            principal: &self.principal,
            request_route: route,
            logging: Some(&self.logging),
        }
    }

    pub(crate) async fn run(
        &self,
        incoming: Vec<Result<StreamItem, UpstreamError>>,
        route: Option<&str>,
    ) -> Outcome {
        let mut data = self.request_data.clone();
        let wrapper = self.wrapper(route);
        let items = wrapper
            .wrap(stream::iter(incoming), &self.api_key, &mut data)
            .collect()
            .await;
        Outcome {
            items,
            request_data: data,
        }
    }

    pub(crate) async fn gate(
        &self,
        call_type: CallType,
        incoming: Vec<Result<StreamItem, StreamWrapError>>,
        data: RequestData,
    ) -> (Vec<Result<StreamItem, StreamWrapError>>, RequestData) {
        let translation = self.registry.get(call_type).unwrap();
        let shared = SharedRequestData(Arc::new(Mutex::new(data)));
        let params = GateParams {
            source: &self.pipelines,
            pipelines: self.pipelines.pipelines.clone(),
            principal: &self.principal,
            call_type,
            translation: &translation.translation,
            shared: SharedRequestData::clone(&shared),
            runner: &self.runner,
        };
        let items = gate_with_pipelines(Box::pin(stream::iter(incoming)), params)
            .collect()
            .await;
        (
            items,
            shared
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }

    pub(crate) fn translation(&self, call_type: CallType) -> &FakeTranslation {
        &self.registry.get(call_type).unwrap().translation
    }
}

pub(crate) fn pipeline(name: &str) -> PolicyPipelines {
    vec![(
        name.to_owned(),
        GuardrailPipeline {
            mode: PipelineMode::PostCall,
            steps: Vec::new(),
        },
    )]
}
