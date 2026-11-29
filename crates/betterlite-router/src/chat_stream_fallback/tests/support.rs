use std::collections::{BTreeMap, VecDeque};

use betterlite_error::error::details::{RateLimitDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::stream::chunk::{
    Choice, Chunk, Delta, Function, ThinkingBlock, ThinkingKind, ToolCall,
};

use crate::chat_stream_fallback::ChatStreamFallback;
use crate::chat_stream_fallback::adoption::{StreamItem, Streamed};
use crate::chat_stream_fallback::error::ChatStreamFallbackError;
use crate::chat_stream_fallback::ports::{
    Arguments, DeploymentHold, FallbackResponse, FallbackStream, Launch, StreamFailure,
    WrapperState, mid_stream_failure,
};
use crate::chat_stream_fallback::testing::{
    CloseLog, LaunchLog, ScriptedFallback, ScriptedHold, ScriptedLauncher, ScriptedPrimary,
};
use crate::model_catalog_lookup::alias::AliasMap;
use crate::router_predicates::JsonMap;

pub(crate) const MODEL: &str = "gpt-4o";
pub(crate) const PROVIDER: &str = "openai";

const EMPTY_CONTEXT: ErrorContext = ErrorContext {
    message: String::new(),
    model: None,
    provider: None,
    max_retries: None,
    num_retries: None,
    body_type: None,
    body_param: None,
    body_code: None,
};

pub(crate) fn context(message: &str) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: Some(MODEL.to_owned()),
        provider: Some(PROVIDER.to_owned()),
        ..EMPTY_CONTEXT
    }
}

pub(crate) fn rate_limit(message: &str) -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: context(message),
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    }))
}

pub(crate) fn internal_server(message: &str) -> ErrorClass {
    ErrorClass::InternalServer(Box::new(context(message)))
}

pub(crate) fn service_unavailable(message: &str) -> ErrorClass {
    ErrorClass::ServiceUnavailable(Box::new(context(message)))
}

pub(crate) fn bad_request(message: &str) -> ErrorClass {
    ErrorClass::BadRequest(Box::new(ResponseDetails::from(context(message))))
}

pub(crate) fn authentication(message: &str) -> ErrorClass {
    ErrorClass::Authentication(Box::new(ResponseDetails::from(context(message))))
}

pub(crate) fn not_found(message: &str) -> ErrorClass {
    ErrorClass::NotFound(Box::new(ResponseDetails::from(context(message))))
}

pub(crate) fn unprocessable(message: &str) -> ErrorClass {
    ErrorClass::UnprocessableEntity(Box::new(ResponseDetails::from(context(message))))
}

// mid_stream_failure with this crate's model and provider: every commit boundary goes through it.
pub(crate) fn failure(class: ErrorClass, generated: &str, pre_first_chunk: bool) -> StreamFailure {
    mid_stream_failure(
        class,
        generated.to_owned(),
        pre_first_chunk,
        MODEL,
        Some(PROVIDER),
    )
}

// A stream error reported without a provider, as an exception built without llm_provider spells it.
pub(crate) fn providerless_failure(class: ErrorClass) -> StreamFailure {
    mid_stream_failure(class, String::new(), true, MODEL, None)
}

// The failure the wrapper raises after a role-only first chunk: pre-first-chunk is already over.
pub(crate) fn busy() -> StreamFailure {
    failure(rate_limit("busy"), "", false)
}

fn base_delta() -> Delta {
    Delta {
        role: None,
        content: None,
        refusal: None,
        tool_calls: None,
        function_call: None,
        reasoning_content: None,
        thinking_blocks: None,
    }
}

pub(crate) fn role_delta(role: &str) -> Delta {
    Delta {
        role: Some(role.to_owned()),
        ..base_delta()
    }
}

pub(crate) fn content_delta(content: &str) -> Delta {
    Delta {
        content: Some(content.to_owned()),
        ..base_delta()
    }
}

pub(crate) fn reasoning_delta(content: &str) -> Delta {
    Delta {
        reasoning_content: Some(content.to_owned()),
        ..base_delta()
    }
}

// The delta kind a case covers: each one carries output the commit check reads.
#[derive(Clone, Copy)]
pub(crate) enum GeneratedDelta<'text> {
    Tool(&'text str),
    Function(&'text str),
    Thinking(&'text str),
}

pub(crate) fn generated_delta(kind: GeneratedDelta<'_>) -> Delta {
    match kind {
        GeneratedDelta::Tool(arguments) => Delta {
            tool_calls: Some(vec![ToolCall {
                index: 0,
                id: Some(String::from("call-1")),
                kind: Some(String::from("function")),
                function: Some(Function {
                    name: Some(String::from("lookup")),
                    arguments: arguments.to_owned(),
                }),
            }]),
            ..base_delta()
        },
        GeneratedDelta::Function(arguments) => Delta {
            function_call: Some(Function {
                name: Some(String::from("lookup")),
                arguments: arguments.to_owned(),
            }),
            ..base_delta()
        },
        GeneratedDelta::Thinking(thinking) => Delta {
            thinking_blocks: Some(vec![ThinkingBlock {
                kind: ThinkingKind::Thinking,
                thinking: Some(thinking.to_owned()),
                signature: None,
                data: None,
                cache_control: None,
            }]),
            ..base_delta()
        },
    }
}

pub(crate) fn empty_delta() -> Delta {
    base_delta()
}

pub(crate) fn empty_tool_delta() -> Delta {
    Delta {
        tool_calls: Some(Vec::new()),
        ..base_delta()
    }
}

pub(crate) fn empty_thinking_delta() -> Delta {
    Delta {
        thinking_blocks: Some(Vec::new()),
        ..base_delta()
    }
}

pub(crate) fn choice(delta: Delta) -> Choice {
    Choice {
        index: 0,
        delta,
        finish_reason: None,
        logprobs: None,
    }
}

pub(crate) fn chunk(delta: Delta, usage: Option<ChatUsage>) -> Chunk {
    Chunk {
        id: String::from("chatcmpl-test"),
        object: String::from("chat.completion.chunk"),
        created: 1,
        model: String::from(MODEL),
        choices: vec![choice(delta)],
        usage,
        system_fingerprint: None,
        service_tier: None,
    }
}

pub(crate) fn without_choices(delta: Delta) -> Chunk {
    Chunk {
        choices: Vec::new(),
        ..chunk(delta, None)
    }
}

pub(crate) fn usage(prompt: u64, completion: u64, total: u64) -> ChatUsage {
    ChatUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    }
}

pub(crate) fn usage_chunk(prompt: u64, completion: u64, total: u64) -> Chunk {
    chunk(empty_delta(), Some(usage(prompt, completion, total)))
}

pub(crate) fn item(chunk: Chunk) -> StreamItem {
    StreamItem {
        chunk,
        hidden: None,
    }
}

pub(crate) fn hidden_item(chunk: Chunk, hidden: JsonObject) -> StreamItem {
    StreamItem {
        chunk,
        hidden: Some(hidden),
    }
}

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(crate) fn object(entries: &[(&str, Json)]) -> JsonObject {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

pub(crate) fn headers(entries: &[(&str, &str)]) -> AdditionalHeaders {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), text(value)))
        .collect()
}

pub(crate) fn steps(
    entries: Vec<Result<StreamItem, StreamFailure>>,
) -> VecDeque<Result<StreamItem, StreamFailure>> {
    entries.into_iter().collect()
}

// One provider stream in a scenario: the identity it reports and the items or failure it serves.
pub(crate) struct Stream {
    pub hidden: JsonObject,
    pub headers: Option<AdditionalHeaders>,
    pub steps: VecDeque<Result<StreamItem, StreamFailure>>,
    pub repoint: Option<(JsonObject, Option<AdditionalHeaders>)>,
}

impl Stream {
    pub(crate) fn new(hidden: JsonObject, headers: Option<AdditionalHeaders>) -> Self {
        Self {
            hidden,
            headers,
            steps: VecDeque::new(),
            repoint: None,
        }
    }

    pub(crate) fn serving(mut self, served: Vec<Result<StreamItem, StreamFailure>>) -> Self {
        self.steps = steps(served);
        self
    }

    pub(crate) fn repointing(
        mut self,
        hidden: JsonObject,
        headers: Option<AdditionalHeaders>,
    ) -> Self {
        self.repoint = Some((hidden, headers));
        self
    }
}

pub(crate) enum FallbackPlan {
    Stream(Stream),
    NonStreaming,
    Fails(StreamFailure),
}

pub(crate) fn fallback_hidden() -> JsonObject {
    object(&[
        ("model_id", text("dep-fallback")),
        (
            "additional_headers",
            Json::Object(object(&[("x-fallback", text("1"))])),
        ),
    ])
}

pub(crate) fn fallback_headers() -> AdditionalHeaders {
    headers(&[("x-reply", "fallback")])
}

// The replacement stream most walks answer with: one content chunk and the identity it reports.
pub(crate) fn fallback_stream() -> Stream {
    Stream::new(fallback_hidden(), Some(fallback_headers()))
        .serving(vec![Ok(item(chunk(content_delta("fallback text"), None)))])
}

// One whole walk: the first attempt, the fallback walk's answer and the request the wrapper carries.
pub(crate) struct Scene {
    pub primary: Stream,
    pub fallback: Option<FallbackPlan>,
    pub kwargs: JsonMap,
    pub messages: Json,
    pub fallbacks: Json,
    pub aliases: AliasMap,
    pub with_slot: bool,
}

impl Scene {
    pub(crate) fn new(primary: Stream, fallback: Option<FallbackPlan>) -> Self {
        Self {
            primary,
            fallback,
            kwargs: JsonMap::new(),
            messages: Json::List(Vec::new()),
            fallbacks: Json::Null,
            aliases: AliasMap::new(),
            with_slot: true,
        }
    }
}

// Everything the wrapper and the walk left behind once the stream ended, failed or was closed.
pub(crate) struct Outcome {
    pub events: Vec<Streamed>,
    pub error: Option<ChatStreamFallbackError>,
    pub closes: Vec<String>,
    pub launches: Vec<Launch>,
    pub model: String,
    pub provider: Option<String>,
    pub hidden: JsonObject,
    pub base_hidden: Option<JsonObject>,
    pub headers: Option<AdditionalHeaders>,
    pub adopted: bool,
}

pub(crate) struct Driver {
    pub service: ChatStreamFallback,
    pub log: CloseLog,
    pub launches: LaunchLog,
}

fn launcher_script(
    plan: Option<FallbackPlan>,
    log: CloseLog,
) -> (
    VecDeque<Result<FallbackResponse, StreamFailure>>,
    StreamFailure,
) {
    let exhausted = failure(
        internal_server("the fallback walk had no scripted answer"),
        "",
        false,
    );
    let mut responses = VecDeque::new();
    match plan {
        None => {}
        Some(FallbackPlan::Stream(stream)) => {
            let served: Box<dyn FallbackStream> = Box::new(ScriptedFallback {
                steps: stream.steps,
                hidden: stream.hidden,
                headers: stream.headers,
                repoint: stream.repoint,
                log,
            });
            responses.push_back(Ok(FallbackResponse::Stream(served)));
        }
        Some(FallbackPlan::NonStreaming) => {
            responses.push_back(Ok(FallbackResponse::NonStreaming));
        }
        Some(FallbackPlan::Fails(stream_failure)) => responses.push_back(Err(stream_failure)),
    }
    (responses, exhausted)
}

fn slot_for(with_slot: bool, log: &CloseLog) -> Option<Box<dyn DeploymentHold>> {
    if with_slot {
        let held: Box<dyn DeploymentHold> = Box::new(ScriptedHold { log: log.clone() });
        Some(held)
    } else {
        None
    }
}

pub(crate) fn start(scene: Scene) -> Driver {
    let Scene {
        primary,
        fallback,
        kwargs,
        messages,
        fallbacks,
        aliases,
        with_slot,
    } = scene;
    let log = CloseLog::default();
    let launches = LaunchLog::default();
    let slot = slot_for(with_slot, &log);
    let first = Box::new(ScriptedPrimary {
        steps: primary.steps,
        log: log.clone(),
    });
    let (responses, exhausted) = launcher_script(fallback, log.clone());
    let launcher = Box::new(ScriptedLauncher {
        responses,
        exhausted,
        log: launches.clone(),
    });
    let state = WrapperState {
        model: String::from(MODEL),
        provider: Some(String::from(PROVIDER)),
        hidden_params: primary.hidden,
        response_headers: primary.headers,
    };
    let arguments = Arguments {
        model_group: String::from(MODEL),
        messages,
        kwargs,
        aliases,
        fallbacks,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
    };
    Driver {
        service: ChatStreamFallback::new(first, launcher, slot, state, arguments),
        log,
        launches,
    }
}

impl Driver {
    pub(crate) async fn take(
        &mut self,
        limit: Option<usize>,
    ) -> (Vec<Streamed>, Option<ChatStreamFallbackError>) {
        let mut events = Vec::new();
        let mut error = None;
        while limit.is_none_or(|bound| events.len() < bound) {
            match self.service.next().await {
                Ok(Some(event)) => events.push(event),
                Ok(None) => break,
                Err(raised) => {
                    error = Some(raised);
                    break;
                }
            }
        }
        (events, error)
    }

    pub(crate) fn outcome(
        &self,
        events: Vec<Streamed>,
        error: Option<ChatStreamFallbackError>,
    ) -> Outcome {
        Outcome {
            events,
            error,
            closes: self.log.entries(),
            launches: self.launches.entries(),
            model: self.service.model.clone(),
            provider: self.service.provider.clone(),
            hidden: self.service.hidden_params.clone(),
            base_hidden: self.service.base_hidden_params.clone(),
            headers: self.service.response_headers.clone(),
            adopted: self.service.adopted,
        }
    }
}

pub(crate) async fn run(scene: Scene) -> Outcome {
    let mut driver = start(scene);
    let (events, error) = driver.take(None).await;
    driver.outcome(events, error)
}

pub(crate) async fn cancel_after(scene: Scene, count: usize) -> Outcome {
    let mut driver = start(scene);
    let (events, error) = driver.take(Some(count)).await;
    driver.service.close().await;
    driver.outcome(events, error)
}

pub(crate) fn chunk_of(event: &Streamed) -> &Chunk {
    match event {
        Streamed::Chunk(item) => &item.chunk,
        Streamed::Empty => panic!("the stream yielded a non-streaming placeholder"),
    }
}

pub(crate) fn delta_of(event: &Streamed) -> &Delta {
    &chunk_of(event).choices.first().expect("one choice").delta
}

pub(crate) fn content_of(event: &Streamed) -> Option<String> {
    delta_of(event).content.clone()
}

pub(crate) fn hidden_of(event: &Streamed) -> Option<&JsonObject> {
    match event {
        Streamed::Chunk(item) => item.hidden.as_ref(),
        Streamed::Empty => None,
    }
}

pub(crate) fn usage_of(event: &Streamed) -> Option<&ChatUsage> {
    chunk_of(event).usage.as_ref()
}

pub(crate) fn raised(outcome: &Outcome) -> &ErrorClass {
    let Some(ChatStreamFallbackError::Raised { class }) = outcome.error.as_ref() else {
        panic!("the stream raised no provider error");
    };
    class
}
