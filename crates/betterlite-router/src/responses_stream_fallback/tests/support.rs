use std::collections::{BTreeMap, VecDeque};

use betterlite_error::error::details::{
    MidStreamFallbackDetails, MidStreamStatus, RateLimitDetails, ResponseDetails,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::event_types::{
    OutputTextDeltaEvent, ResponseEvent,
};
use betterlite_openai::api::responses_event_records::records::{
    GenericEvent, KnownResponseEvent, ResponsesAPIStreamingResponse,
};
use betterlite_openai::api::responses_objects::{ResponseApiUsage, ResponsesApiResponse};
use betterlite_openai::stream::chunk::Chunk;

use crate::chat_stream_fallback::ports::{Launch, StreamFailure, mid_stream_failure};
use crate::model_catalog_lookup::alias::AliasMap;
use crate::responses_stream_fallback::ResponsesStreamFallback;
use crate::responses_stream_fallback::adoption::{StreamItem, Streamed};
use crate::responses_stream_fallback::ports::{Arguments, FallbackResponse, WrapperState};
use crate::responses_stream_fallback::testing::{
    CloseLog, LaunchLog, ScriptedFallback, ScriptedLauncher, ScriptedPrimary,
};
use crate::responses_stream_fallback::{ResponsesStreamFallbackError, StreamIdentity};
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

pub(crate) fn bad_request(message: &str) -> ErrorClass {
    ErrorClass::BadRequest(Box::new(ResponseDetails::from(context(message))))
}

pub(crate) fn content_policy(message: &str) -> ErrorClass {
    ErrorClass::ContentPolicyViolation(Box::new(ResponseDetails::from(context(message))))
}

// mid_stream_failure with this crate's model and provider: the wrapper names every stream failure.
pub(crate) fn failure(class: ErrorClass, generated: &str, pre_first_chunk: bool) -> StreamFailure {
    mid_stream_failure(
        class,
        generated.to_owned(),
        pre_first_chunk,
        MODEL,
        Some(PROVIDER),
    )
}

// The failure the wrapper reports once output has started.
pub(crate) fn busy() -> StreamFailure {
    failure(rate_limit("busy"), "", false)
}

// A mid-stream envelope that still carries the exception LiteLLM's content-policy dispatch reads.
pub(crate) fn wrapped(original: ErrorClass) -> StreamFailure {
    StreamFailure {
        class: ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
            context: context("wrapped"),
            original_status: MidStreamStatus(original.metadata().status_code),
            generated_content: String::new(),
            is_pre_first_chunk: true,
        })),
        original: Some(original),
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Counts {
    pub(crate) input: i64,
    pub(crate) output: i64,
    pub(crate) total: i64,
}

pub(crate) const fn counts(input: i64, output: i64, total: i64) -> Counts {
    Counts {
        input,
        output,
        total,
    }
}

pub(crate) fn responses_usage(input: i64, output: i64, total: i64) -> ResponseApiUsage {
    ResponseApiUsage {
        input_tokens: input,
        input_tokens_details: None,
        output_tokens: output,
        output_tokens_details: None,
        total_tokens: total,
        cost: None,
        extra: BTreeMap::new(),
    }
}

pub(crate) fn responses_event(payload: &str) -> ResponsesAPIStreamingResponse {
    serde_json::from_str(payload).expect("the responses event parses")
}

// One response lifecycle event as the wire spells it, with usage only on the terminal ones.
fn lifecycle_event(kind: &str, id: &str, usage: Option<Counts>) -> ResponsesAPIStreamingResponse {
    let suffix = usage.map_or_else(String::new, |counts| {
        format!(
            r#","usage":{{"input_tokens":{},"output_tokens":{},"total_tokens":{}}}"#,
            counts.input, counts.output, counts.total
        )
    });
    let payload = [
        "{\"type\":\"response.",
        kind,
        "\",\"response\":{\"id\":\"",
        id,
        "\",\"created_at\":1,\"output\":[]",
        suffix.as_str(),
        "}}",
    ]
    .concat();
    responses_event(&payload)
}

pub(crate) fn created(id: &str) -> ResponsesAPIStreamingResponse {
    lifecycle_event("created", id, None)
}

pub(crate) fn in_progress(id: &str) -> ResponsesAPIStreamingResponse {
    lifecycle_event("in_progress", id, None)
}

pub(crate) fn completed(id: &str, usage: Option<Counts>) -> ResponsesAPIStreamingResponse {
    lifecycle_event("completed", id, usage)
}

pub(crate) fn incomplete(id: &str, usage: Option<Counts>) -> ResponsesAPIStreamingResponse {
    lifecycle_event("incomplete", id, usage)
}

pub(crate) fn failed(id: &str, usage: Option<Counts>) -> ResponsesAPIStreamingResponse {
    lifecycle_event("failed", id, usage)
}

// A lifecycle event with no field typed for it on our side, as a provider may still send it.
pub(crate) fn generic_event(kind: &str) -> ResponsesAPIStreamingResponse {
    ResponsesAPIStreamingResponse::Generic(GenericEvent {
        r#type: kind.to_owned(),
        extra: BTreeMap::new(),
    })
}

pub(crate) fn delta(text: &str) -> ResponsesAPIStreamingResponse {
    ResponsesAPIStreamingResponse::Known(Box::new(KnownResponseEvent::OutputTextDelta(
        OutputTextDeltaEvent {
            item_id: String::from("item-1"),
            output_index: 0,
            content_index: 0,
            delta: text.to_owned(),
            extra: BTreeMap::new(),
        },
    )))
}

pub(crate) fn item(event: ResponsesAPIStreamingResponse) -> StreamItem {
    StreamItem {
        event,
        hidden: None,
    }
}

pub(crate) fn hidden_item(event: ResponsesAPIStreamingResponse, hidden: JsonObject) -> StreamItem {
    StreamItem {
        event,
        hidden: Some(hidden),
    }
}

// A terminal event's class declares _hidden_params, so it always reaches the wrapper with a map.
pub(crate) fn completed_item(event: ResponsesAPIStreamingResponse) -> StreamItem {
    hidden_item(event, JsonObject::new())
}

// A chat chunk the bridge iterator collected, carrying the counts stream_chunk_builder reads.
pub(crate) fn usage_chunk(prompt: u64, completion: u64, total: u64) -> Chunk {
    let payload = format!(
        r#"{{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[],"usage":{{"prompt_tokens":{prompt},"completion_tokens":{completion},"total_tokens":{total}}}}}"#
    );
    serde_json::from_str(&payload).expect("the usage chunk parses")
}

pub(crate) fn whole_response(id: &str) -> Box<ResponsesApiResponse> {
    let payload = ["{\"id\":\"", id, "\",\"created_at\":1,\"output\":[]}"].concat();
    Box::new(serde_json::from_str(&payload).expect("the whole response parses"))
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

// The chain the router configures for every request, before a request overrides it.
pub(crate) struct Chains {
    pub(crate) fallbacks: Json,
    pub(crate) context_window: Json,
    pub(crate) content_policy: Json,
}

impl Chains {
    pub(crate) fn none() -> Self {
        Self {
            fallbacks: Json::Null,
            context_window: Json::Null,
            content_policy: Json::Null,
        }
    }

    pub(crate) fn with_fallbacks(chain: Json) -> Self {
        Self {
            fallbacks: chain,
            ..Self::none()
        }
    }
}

// The fallback walk's second answer: the probe scripts one, so this only guards the call.
pub(crate) fn exhausted() -> StreamFailure {
    failure(
        internal_server("the fallback walk had no scripted answer"),
        "",
        false,
    )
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

// The replacement stream most walks answer with: the fallback's announcement and its completed event.
pub(crate) fn fallback_stream() -> Stream {
    let hidden = fallback_hidden();
    let steps = VecDeque::from(vec![
        Ok(item(created("resp-fallback"))),
        Ok(completed_item(completed(
            "resp-fallback",
            Some(counts(2, 3, 5)),
        ))),
    ]);
    Stream {
        hidden,
        steps,
        completed: None,
        collected: Vec::new(),
    }
}

// One provider stream in a scenario: the identity it reports and the items or failure it serves.
#[derive(Default)]
pub(crate) struct Stream {
    pub(crate) hidden: JsonObject,
    pub(crate) steps: VecDeque<Result<StreamItem, StreamFailure>>,
    pub(crate) completed: Option<ResponsesAPIStreamingResponse>,
    pub(crate) collected: Vec<Chunk>,
}

impl Stream {
    pub(crate) fn with_hidden(mut self, hidden: JsonObject) -> Self {
        self.hidden = hidden;
        self
    }

    pub(crate) fn serving(mut self, served: Vec<Result<StreamItem, StreamFailure>>) -> Self {
        self.steps = served.into_iter().collect();
        self
    }

    // The terminal event the source iterator latched without yielding it.
    pub(crate) fn latching(mut self, event: ResponsesAPIStreamingResponse) -> Self {
        self.completed = Some(event);
        self
    }
}

pub(crate) enum FallbackPlan {
    // boxed to satisfy the denied clippy::large_enum_variant lint
    Stream(Box<Stream>),
    NonStreaming {
        response: Box<ResponsesApiResponse>,
        hidden: JsonObject,
    },
    Fails(StreamFailure),
}

fn fallback_response(plan: FallbackPlan, log: CloseLog) -> Result<FallbackResponse, StreamFailure> {
    match plan {
        FallbackPlan::Stream(stream) => {
            let Stream { hidden, steps, .. } = *stream;
            Ok(FallbackResponse::Stream(Box::new(ScriptedFallback {
                steps,
                hidden,
                log,
            })))
        }
        FallbackPlan::NonStreaming { response, hidden } => Ok(FallbackResponse::NonStreaming {
            response,
            hidden_params: hidden,
        }),
        FallbackPlan::Fails(failure) => Err(failure),
    }
}

// One whole walk: the first attempt, the fallback walk's answer and the request the wrapper carries.
pub(crate) struct Scene {
    pub(crate) primary: Stream,
    pub(crate) fallback: Option<FallbackPlan>,
    pub(crate) kwargs: JsonMap,
    pub(crate) aliases: AliasMap,
    pub(crate) chains: Chains,
}

impl Scene {
    pub(crate) fn new(primary: Stream, fallback: Option<FallbackPlan>) -> Self {
        let mut kwargs = JsonMap::new();
        kwargs.insert(String::from("model"), text(MODEL));
        kwargs.insert(String::from("input"), text("Say hi"));
        Self {
            primary,
            fallback,
            kwargs,
            aliases: AliasMap::new(),
            chains: Chains::none(),
        }
    }
}

// Everything the wrapper and the walk left behind once the stream ended, failed or was closed.
pub(crate) struct Outcome {
    pub(crate) events: Vec<Streamed>,
    pub(crate) error: Option<ResponsesStreamFallbackError>,
    pub(crate) closes: Vec<String>,
    pub(crate) launches: Vec<Launch>,
    pub(crate) model: String,
    pub(crate) provider: Option<String>,
    pub(crate) hidden: JsonObject,
    pub(crate) adopted: bool,
    pub(crate) completed: Option<ResponsesAPIStreamingResponse>,
}

pub(crate) struct Driver {
    pub(crate) service: ResponsesStreamFallback,
    pub(crate) log: CloseLog,
    pub(crate) launches: LaunchLog,
}

pub(crate) fn start(scene: Scene) -> Driver {
    let log = CloseLog::default();
    let launch_log = LaunchLog::default();
    let primary = Box::new(ScriptedPrimary {
        steps: scene.primary.steps,
        collected: scene.primary.collected,
        completed: scene.primary.completed,
        log: log.clone(),
    });
    let launcher = Box::new(scripted_launcher(scene.fallback, &log, &launch_log));
    let state = WrapperState {
        model: String::from(MODEL),
        provider: Some(String::from(PROVIDER)),
        hidden_params: scene.primary.hidden,
    };
    let arguments = Arguments {
        model_group: String::from(MODEL),
        kwargs: scene.kwargs,
        aliases: scene.aliases,
        fallbacks: scene.chains.fallbacks,
        context_window_fallbacks: scene.chains.context_window,
        content_policy_fallbacks: scene.chains.content_policy,
    };
    Driver {
        service: ResponsesStreamFallback::new(primary, launcher, state, arguments),
        log,
        launches: launch_log,
    }
}

fn scripted_launcher(
    plan: Option<FallbackPlan>,
    log: &CloseLog,
    launch_log: &LaunchLog,
) -> ScriptedLauncher {
    let mut responses = VecDeque::new();
    if let Some(chosen) = plan {
        responses.push_back(fallback_response(chosen, log.clone()));
    }
    ScriptedLauncher {
        responses,
        exhausted: exhausted(),
        log: launch_log.clone(),
    }
}

impl Driver {
    pub(crate) async fn take(
        &mut self,
        limit: Option<usize>,
    ) -> (Vec<Streamed>, Option<ResponsesStreamFallbackError>) {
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
        error: Option<ResponsesStreamFallbackError>,
    ) -> Outcome {
        let identity = StreamIdentity::from(&self.service);
        Outcome {
            events,
            error,
            closes: self.log.entries(),
            launches: self.launches.entries(),
            model: identity.model.to_owned(),
            provider: identity.provider.map(str::to_owned),
            hidden: identity.hidden_params.clone(),
            adopted: identity.adopted,
            completed: identity.completed_response.cloned(),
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

pub(crate) fn item_of(streamed: &Streamed) -> &StreamItem {
    let Streamed::Event(item) = streamed else {
        panic!("the stream yielded a whole response");
    };
    item.as_ref()
}

pub(crate) fn whole_of(streamed: &Streamed) -> &ResponsesApiResponse {
    let Streamed::Response(response) = streamed else {
        panic!("the stream yielded an event");
    };
    response.as_ref()
}

pub(crate) fn event_of(streamed: &Streamed) -> &ResponsesAPIStreamingResponse {
    &item_of(streamed).event
}

pub(crate) fn hidden_of(streamed: &Streamed) -> Option<&JsonObject> {
    item_of(streamed).hidden.as_ref()
}

fn known(event: &ResponsesAPIStreamingResponse) -> Option<&KnownResponseEvent> {
    let ResponsesAPIStreamingResponse::Known(record) = event else {
        return None;
    };
    Some(record.as_ref())
}

fn response_event(known: &KnownResponseEvent) -> Option<&ResponseEvent> {
    let (KnownResponseEvent::ResponseCreated(event)
    | KnownResponseEvent::ResponseInProgress(event)
    | KnownResponseEvent::ResponseCompleted(event)
    | KnownResponseEvent::ResponseFailed(event)
    | KnownResponseEvent::ResponseIncomplete(event)) = known
    else {
        return None;
    };
    Some(event)
}

pub(crate) fn response_id(event: &ResponsesAPIStreamingResponse) -> Option<&str> {
    Some(response_event(known(event)?)?.response.id.as_str())
}

pub(crate) fn delta_of(event: &ResponsesAPIStreamingResponse) -> Option<&str> {
    let KnownResponseEvent::OutputTextDelta(record) = known(event)? else {
        return None;
    };
    Some(record.delta.as_str())
}

pub(crate) fn usage_of(event: &ResponsesAPIStreamingResponse) -> Option<&ResponseApiUsage> {
    response_event(known(event)?)?.response.usage.as_ref()
}

pub(crate) fn raised(outcome: &Outcome) -> &ErrorClass {
    let Some(ResponsesStreamFallbackError::Raised { class }) = outcome.error.as_ref() else {
        panic!("the stream raised no provider error");
    };
    class
}

pub(crate) fn launch(outcome: &Outcome) -> &Launch {
    let Some(launch) = outcome.launches.first() else {
        panic!("the fallback walk was never launched");
    };
    launch
}

pub(crate) fn ids(outcome: &Outcome) -> Vec<Option<&str>> {
    outcome
        .events
        .iter()
        .map(|event| response_id(event_of(event)))
        .collect()
}
