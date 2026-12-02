use std::collections::{BTreeMap, VecDeque};

use betterlite_core::api::messages_agentic_stream::LEAK_ERROR_FRAME;
use betterlite_error::error::details::{
    ApiDetails, MidStreamFallbackDetails, MidStreamStatus, RateLimitDetails, ResponseDetails,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;

use crate::chat_stream_fallback::ports::{Launch, StreamFailure, mid_stream_failure};
use crate::model_catalog_lookup::alias::AliasMap;
use crate::native_stream_fallback::ports::{Arguments, FallbackResponse, WrapperState};
use crate::native_stream_fallback::testing::{
    CloseLog, LaunchLog, ScriptedFallback, ScriptedLauncher, ScriptedPrimary,
};
use crate::native_stream_fallback::{
    NativeStreamFallback, NativeStreamFallbackError, StreamIdentity,
};
use crate::router_predicates::JsonMap;

pub(crate) const MODEL: &str = "claude-probe";
pub(crate) const FALLBACK_MODEL: &str = "fallback-claude";

fn context(message: &str) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: Some(MODEL.to_owned()),
        provider: Some(String::from("anthropic")),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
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

pub(crate) fn api_error(message: &str, status: u16) -> ErrorClass {
    ErrorClass::Api(Box::new(ApiDetails {
        context: context(message),
        status,
    }))
}

pub(crate) fn content_policy(message: &str) -> ErrorClass {
    ErrorClass::ContentPolicyViolation(Box::new(ResponseDetails::from(context(message))))
}

// The bridge path's failure: the wrapper already named the exception the fallback walk triggers on.
pub(crate) fn failure(class: ErrorClass, generated: &str, pre_first_chunk: bool) -> StreamFailure {
    mid_stream_failure(
        class,
        generated.to_owned(),
        pre_first_chunk,
        MODEL,
        Some("anthropic"),
    )
}

// The transport path's failure: a raise that carries no mid-stream envelope of its own.
pub(crate) fn plain(class: ErrorClass) -> StreamFailure {
    StreamFailure {
        class,
        original: None,
    }
}

// A mid-stream envelope carrying the exception the fallback walk unwraps.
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

pub(crate) fn frame(event: &str, payload: &str) -> Vec<u8> {
    format!("event: {event}\ndata: {payload}\n\n").into_bytes()
}

pub(crate) fn message_start(model: &str, input_tokens: u64) -> Vec<u8> {
    frame(
        "message_start",
        &format!(
            "{{\"type\": \"message_start\", \"message\": {{\"id\": \"msg-1\", \"type\": \"message\", \"role\": \"assistant\", \"content\": [], \"model\": \"{model}\", \"stop_reason\": null, \"stop_sequence\": null, \"usage\": {{\"input_tokens\": {input_tokens}, \"output_tokens\": 0}}}}}}"
        ),
    )
}

pub(crate) fn start() -> Vec<u8> {
    message_start(MODEL, 3)
}

pub(crate) fn content_start() -> Vec<u8> {
    frame(
        "content_block_start",
        "{\"type\": \"content_block_start\", \"index\": 0, \"content_block\": {\"type\": \"text\", \"text\": \"\"}}",
    )
}

pub(crate) fn content_delta(text: &str) -> Vec<u8> {
    frame(
        "content_block_delta",
        &format!(
            "{{\"type\": \"content_block_delta\", \"index\": 0, \"delta\": {{\"type\": \"text_delta\", \"text\": \"{text}\"}}}}"
        ),
    )
}

pub(crate) fn message_delta(output_tokens: u64) -> Vec<u8> {
    frame(
        "message_delta",
        &format!(
            "{{\"type\": \"message_delta\", \"delta\": {{\"stop_reason\": \"end_turn\", \"stop_sequence\": null}}, \"usage\": {{\"output_tokens\": {output_tokens}}}}}"
        ),
    )
}

pub(crate) fn message_stop() -> Vec<u8> {
    frame("message_stop", "{\"type\": \"message_stop\"}")
}

pub(crate) fn ping() -> Vec<u8> {
    frame("ping", "{\"type\": \"ping\"}")
}

pub(crate) fn provider_error(error_type: &str, message: &str) -> Vec<u8> {
    frame(
        "error",
        &format!(
            "{{\"type\": \"error\", \"error\": {{\"type\": \"{error_type}\", \"message\": \"{message}\"}}}}"
        ),
    )
}

pub(crate) fn refusal() -> Vec<u8> {
    frame(
        "message_delta",
        "{\"type\": \"message_delta\", \"delta\": {\"stop_reason\": \"refusal\", \"stop_details\": {\"type\": \"refusal\", \"category\": \"cyber\"}}, \"usage\": {\"output_tokens\": 0}}",
    )
}

pub(crate) fn refusal_without_details() -> Vec<u8> {
    frame(
        "message_delta",
        "{\"type\": \"message_delta\", \"delta\": {\"stop_reason\": \"refusal\"}, \"usage\": {\"output_tokens\": 0}}",
    )
}

pub(crate) fn gateway_verdict() -> Vec<u8> {
    LEAK_ERROR_FRAME.to_vec()
}

pub(crate) fn text(frame: &[u8]) -> String {
    String::from_utf8(frame.to_vec()).unwrap()
}

pub(crate) fn hidden(model_id: &str, headers: &[(&str, &str)]) -> JsonObject {
    let mut additional = JsonObject::new();
    for (key, value) in headers {
        additional.insert((*key).to_owned(), Json::Text((*value).to_owned()));
    }
    let mut object = JsonObject::new();
    object.insert(String::from("model_id"), Json::Text(model_id.to_owned()));
    object.insert(String::from("additional_headers"), Json::Object(additional));
    object
}

pub(crate) fn list(values: &[&str]) -> Json {
    Json::List(
        values
            .iter()
            .map(|value| Json::Text((*value).to_owned()))
            .collect(),
    )
}

// A complete Messages response a fallback can resolve to for a streaming request.
pub(crate) fn synthesized_response() -> Json {
    serde_json::from_str(
        r#"{"id": "msg-fallback", "type": "message", "role": "assistant", "model": "claude-fallback", "content": [{"type": "text", "text": "hi"}], "stop_reason": "end_turn", "stop_sequence": null, "usage": {"input_tokens": 4, "output_tokens": 2}, "_hidden_params": {"model_id": "dep-fallback"}}"#,
    )
    .unwrap()
}

pub(crate) fn kwargs() -> JsonMap {
    let mut metadata = IndexMap::new();
    metadata.insert(String::from("model_group"), Json::Text(MODEL.to_owned()));
    metadata.insert(String::from("model_group_alias"), Json::Null);
    let mut request = JsonMap::new();
    request.insert(String::from("model"), Json::Text(MODEL.to_owned()));
    request.insert(String::from("litellm_metadata"), Json::Object(metadata));
    request
}

pub(crate) struct Scene {
    pub(crate) can_fall_back: bool,
    pub(crate) refusal_available: bool,
    pub(crate) hidden: JsonObject,
    pub(crate) primary_steps: Vec<Result<Vec<u8>, StreamFailure>>,
    pub(crate) fallback_steps: Vec<Result<Vec<u8>, StreamFailure>>,
    pub(crate) fallback_hidden: JsonObject,
    pub(crate) fallback_model: Option<String>,
    pub(crate) non_streaming: Option<Json>,
    pub(crate) fallback_failure: Option<StreamFailure>,
    pub(crate) log: CloseLog,
    pub(crate) launch_log: LaunchLog,
    pub(crate) request: JsonMap,
    pub(crate) configured_fallbacks: Json,
    pub(crate) configured_context_window: Json,
    pub(crate) configured_content_policy: Json,
}

impl Scene {
    pub(crate) fn new() -> Self {
        Self {
            can_fall_back: true,
            refusal_available: false,
            hidden: JsonObject::new(),
            primary_steps: Vec::new(),
            fallback_steps: Vec::new(),
            fallback_hidden: JsonObject::new(),
            fallback_model: None,
            non_streaming: None,
            fallback_failure: None,
            log: CloseLog::default(),
            launch_log: LaunchLog::default(),
            request: kwargs(),
            configured_fallbacks: Json::Null,
            configured_context_window: Json::Null,
            configured_content_policy: Json::Null,
        }
    }

    pub(crate) fn chains(
        mut self,
        fallbacks: Json,
        context_window: Json,
        content_policy: Json,
    ) -> Self {
        self.configured_fallbacks = fallbacks;
        self.configured_context_window = context_window;
        self.configured_content_policy = content_policy;
        self
    }

    pub(crate) fn request(mut self, request: JsonMap) -> Self {
        self.request = request;
        self
    }

    pub(crate) fn primary(mut self, steps: Vec<Result<Vec<u8>, StreamFailure>>) -> Self {
        self.primary_steps = steps;
        self
    }

    pub(crate) fn fallback(mut self, steps: Vec<Result<Vec<u8>, StreamFailure>>) -> Self {
        self.fallback_steps = steps;
        self
    }

    pub(crate) fn fallback_hidden(mut self, hidden: JsonObject) -> Self {
        self.fallback_hidden = hidden;
        self
    }

    pub(crate) fn fallback_model(mut self, model: &str) -> Self {
        self.fallback_model = Some(model.to_owned());
        self
    }

    pub(crate) fn non_streaming(mut self, response: Json) -> Self {
        self.non_streaming = Some(response);
        self
    }

    pub(crate) fn no_fallback(mut self) -> Self {
        self.can_fall_back = false;
        self
    }

    pub(crate) fn refusal_available(mut self) -> Self {
        self.refusal_available = true;
        self
    }

    pub(crate) fn wrapper_hidden(mut self, hidden: JsonObject) -> Self {
        self.hidden = hidden;
        self
    }

    pub(crate) fn fallback_failure(mut self, failure: StreamFailure) -> Self {
        self.fallback_failure = Some(failure);
        self
    }

    fn fallback_response(&self) -> FallbackResponse {
        let Some(response) = &self.non_streaming else {
            return FallbackResponse::Stream(Box::new(ScriptedFallback {
                steps: VecDeque::from(self.fallback_steps.clone()),
                model: self
                    .fallback_model
                    .clone()
                    .unwrap_or_else(|| MODEL.to_owned()),
                hidden: self.fallback_hidden.clone(),
                log: self.log.clone(),
            }));
        };
        FallbackResponse::NonStreaming(Box::new(response.clone()))
    }

    fn launcher(&self, response: FallbackResponse) -> ScriptedLauncher {
        let responses = self.fallback_failure.as_ref().map_or_else(
            || VecDeque::from([Ok(response)]),
            |failure| VecDeque::from([Err(failure.clone())]),
        );
        ScriptedLauncher {
            responses,
            exhausted: failure(rate_limit("exhausted"), "", false),
            log: self.launch_log.clone(),
        }
    }

    pub(crate) fn build(&self) -> NativeStreamFallback {
        let primary = ScriptedPrimary {
            steps: VecDeque::from(self.primary_steps.clone()),
            model: MODEL.to_owned(),
            log: self.log.clone(),
        };
        let response = self.fallback_response();
        let arguments = Arguments {
            model_group: MODEL.to_owned(),
            kwargs: self.request.clone(),
            aliases: AliasMap::new(),
            fallbacks: self.configured_fallbacks.clone(),
            context_window_fallbacks: self.configured_context_window.clone(),
            content_policy_fallbacks: self.configured_content_policy.clone(),
            can_fall_back: self.can_fall_back,
            refusal_fallback_available: self.refusal_available,
        };
        NativeStreamFallback::new(
            Box::new(primary),
            Box::new(self.launcher(response)),
            WrapperState {
                hidden_params: self.hidden.clone(),
            },
            arguments,
        )
    }
}

pub(crate) fn ok(chunks: Vec<Vec<u8>>) -> Vec<Result<Vec<u8>, StreamFailure>> {
    chunks.into_iter().map(Ok).collect()
}

pub(crate) struct IdentitySnapshot {
    pub(crate) model: Option<String>,
    pub(crate) hidden: JsonObject,
    pub(crate) adopted: bool,
}

pub(crate) struct Outcome {
    pub(crate) frames: Vec<Vec<u8>>,
    pub(crate) error: Option<NativeStreamFallbackError>,
    pub(crate) identity: IdentitySnapshot,
    pub(crate) launches: Vec<Launch>,
    pub(crate) closes: Vec<String>,
}

// No scenario yields this many frames; a scripted fake that ignores its steps never ends its stream.
const MAX_FRAMES: usize = 10_000;

pub(crate) async fn drain(mut service: NativeStreamFallback) -> Outcome {
    let mut frames = Vec::new();
    let error = loop {
        assert!(
            frames.len() < MAX_FRAMES,
            "the stream did not end within {MAX_FRAMES} frames"
        );
        match service.next().await {
            Ok(Some(frame)) => frames.push(frame),
            Ok(None) => break None,
            Err(error) => break Some(error),
        }
    };
    service.close().await;
    let identity = StreamIdentity::from(&service);
    Outcome {
        frames,
        error,
        identity: IdentitySnapshot {
            model: identity.model.map(str::to_owned),
            hidden: identity.hidden_params.clone(),
            adopted: identity.adopted,
        },
        launches: Vec::new(),
        closes: Vec::new(),
    }
}

pub(crate) async fn run(scene: &Scene) -> Outcome {
    let mut outcome = drain(scene.build()).await;
    outcome.launches = scene.launch_log.entries();
    outcome.closes = scene.log.entries();
    outcome
}

impl Outcome {
    pub(crate) fn texts(&self) -> Vec<String> {
        self.frames.iter().map(|frame| text(frame)).collect()
    }
}

pub(crate) fn class_of(outcome: &Outcome) -> &ErrorClass {
    raised_class(outcome.error.as_ref().expect("the stream raises"))
}

pub(crate) fn raised_class(error: &NativeStreamFallbackError) -> &ErrorClass {
    match error {
        NativeStreamFallbackError::Raised { class } => class,
        NativeStreamFallbackError::Preparation(_)
        | NativeStreamFallbackError::ResponseEvents(_) => {
            panic!("the stream failed before it raised a provider error")
        }
    }
}
