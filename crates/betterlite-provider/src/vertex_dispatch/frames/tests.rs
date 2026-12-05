#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::api::chat_response_stream::error::ChatResponseStreamError;
use betterlite_core::api::response_chat_dispatch::error::BridgeStreamError;
use betterlite_core::api::response_chat_dispatch::port::{BridgeStream, TypedChunkStream};
use betterlite_core::message_utilities::response_streams::iterators::ModelResponseIterator;
use betterlite_models::decisions::Json;
use betterlite_models::usage_sum::{CompletionTokensDetails, PromptTokensDetails, Usage};
use betterlite_openai::chat::deployment::vertex::{VertexChatFailure, VertexRejection};
use betterlite_openai::stream::chunk::{Chunk, Delta, Function, ToolCall};
use betterlite_vertex::gemini_candidates::choice::{Delta as GeminiDelta, StreamChoice};
use betterlite_vertex::gemini_http::post::{GeminiPost, OpenFuture, PostFuture, PostRequest};
use betterlite_vertex::gemini_http::stream::{GeminiHttpStream, StreamSetup};
use betterlite_vertex::gemini_metadata::extension::MetadataExtension;
use betterlite_vertex::gemini_response_parts::projection::CallMode;
use betterlite_vertex::gemini_response_parts::tools::{FunctionChunk, ToolCallChunk};
use betterlite_vertex::gemini_stream::StreamOptions;
use betterlite_vertex::gemini_stream::chunk::{Choice as GeminiChoice, StreamChunk};
use betterlite_vertex::vertex_embedding_call::post::PostError;
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use url::Url;
use uuid::Uuid;

use super::{GeminiState, bridge, fake};

// The state tests never read the source; the one that does asks this idle source and gets a refused URL.
struct Idle {
    url: String,
}

impl GeminiPost for Idle {
    fn post<'request>(&'request self, _request: PostRequest<'request>) -> PostFuture<'request> {
        let source = Url::parse(&self.url).expect_err("the idle source refuses its URL");
        Box::pin(async move { Err(PostError::Url(source)) })
    }

    fn open<'request>(&'request self, _request: PostRequest<'request>) -> OpenFuture<'request> {
        let source = Url::parse(&self.url).expect_err("the idle source refuses its URL");
        Box::pin(async move { Err(PostError::Url(source)) })
    }
}

fn source() -> GeminiHttpStream {
    let idle: Arc<dyn GeminiPost> = Arc::new(Idle {
        url: String::from("::"),
    });
    GeminiHttpStream::new(
        StreamSetup {
            url: String::from("https://vertex.example/v1/stream"),
            headers: BTreeMap::new(),
            body: Vec::new(),
            model: String::from("gemini-2.5-flash"),
            supplied: Some(Arc::clone(&idle)),
            pooled: Arc::clone(&idle),
            ids: Box::new(Uuid::new_v4),
        },
        StreamOptions {
            now: 0,
            call_mode: CallMode::Tools,
        },
    )
}

fn state() -> GeminiState {
    GeminiState::new(source())
}

fn usage() -> Usage {
    Usage {
        prompt_tokens: 7,
        completion_tokens: 5,
        total_tokens: 12,
        prompt_tokens_details: Some(PromptTokensDetails {
            text_tokens: Some(4),
            cached_tokens: Some(3),
            audio_tokens: None,
            image_tokens: None,
            video_tokens: None,
            web_search_requests: None,
            google_maps_grounding_requests: None,
            tool_use_tokens: None,
            character_count: None,
            image_count: None,
            video_length_seconds: None,
            audio_length_seconds: None,
            query_count: None,
            cache_write_tokens: None,
            cache_creation_tokens: None,
            cached_tokens_details: None,
        }),
        completion_tokens_details: Some(CompletionTokensDetails {
            reasoning_tokens: Some(2),
            text_tokens: None,
            audio_tokens: None,
            image_tokens: None,
            video_tokens: None,
            accepted_prediction_tokens: None,
            rejected_prediction_tokens: None,
        }),
        numeric_extras: BTreeMap::new(),
    }
}

fn prompt_details() -> BTreeMap<String, Option<u64>> {
    BTreeMap::from([
        (String::from("cached_tokens"), Some(3)),
        (String::from("text_tokens"), Some(4)),
    ])
}

fn completion_details() -> BTreeMap<String, Option<u64>> {
    BTreeMap::from([(String::from("reasoning_tokens"), Some(2))])
}

fn choice(delta: GeminiDelta, finish: &'static str) -> GeminiChoice {
    GeminiChoice::Projected(Box::new(StreamChoice {
        index: 0,
        finish_reason: finish,
        delta,
        logprobs: None,
    }))
}

fn gemini_tool_call() -> ToolCallChunk {
    ToolCallChunk {
        id: String::from("call_1"),
        kind: "function",
        function: gemini_function(),
        index: 0,
        provider_specific_fields: None,
    }
}

fn gemini_function() -> FunctionChunk {
    FunctionChunk {
        name: String::from("get_weather"),
        arguments: String::from("{}"),
        provider_specific_fields: None,
    }
}

fn openai_tool_call() -> ToolCall {
    ToolCall {
        index: 0,
        id: Some(String::from("call_1")),
        kind: Some(String::from("function")),
        function: Some(openai_function()),
    }
}

fn openai_function() -> Function {
    Function {
        name: Some(String::from("get_weather")),
        arguments: String::from("{}"),
    }
}

fn chunk(choices: Vec<GeminiChoice>, reported: Option<Usage>) -> StreamChunk {
    StreamChunk {
        id: String::from("chatcmpl-oracle"),
        created: 1_700_000_000,
        model: Some(String::from("gemini-2.5-flash")),
        choices,
        usage: reported,
        service_tier: Some(String::from("standard")),
        metadata: MetadataExtension::default(),
        traffic_type: None,
        is_finished: false,
    }
}

fn take_frame(state: &mut GeminiState) -> Chunk {
    let bytes = state
        .pending
        .pop_front()
        .expect("the state queued a frame")
        .expect("the frame encodes");
    let text = std::str::from_utf8(&bytes).expect("the frame is utf-8");
    let body = text
        .strip_prefix("data: ")
        .and_then(|rest| rest.strip_suffix("\n\n"))
        .expect("the frame is an SSE data line");
    serde_json::from_str(body).expect("the frame is a chat chunk")
}

#[tokio::test]
async fn close_writes_the_finish_and_the_usage_frames() {
    let mut state = state();
    state.reason = Some(String::from("STOP"));
    state.usage = Some(usage());
    state.close();
    let finish = take_frame(&mut state);
    let parsed = finish
        .choices
        .first()
        .expect("the finish frame carries a choice");
    assert_eq!(parsed.finish_reason.as_deref(), Some("STOP"));
    assert_eq!(parsed.delta, Delta::default());
    let usage_frame = take_frame(&mut state);
    assert!(usage_frame.choices.is_empty());
    let reported = usage_frame.usage.expect("the usage frame carries usage");
    assert_eq!(reported.prompt_tokens, 7);
    assert_eq!(reported.completion_tokens, 5);
    assert_eq!(reported.total_tokens, 12);
    assert_eq!(reported.prompt_tokens_details, Some(prompt_details()));
    assert_eq!(
        reported.completion_tokens_details,
        Some(completion_details())
    );
    assert!(state.next_frame().await.is_none());
}

#[tokio::test]
async fn project_writes_the_choice_and_adopts_the_chunk_metadata() {
    let mut state = state();
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                content: Some(String::from("hello")),
                role: None,
                reasoning_content: None,
                tool_calls: None,
                function_call: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        Some(usage()),
    ));
    assert_eq!(state.id, "chatcmpl-oracle");
    assert_eq!(state.created, 1_700_000_000);
    assert_eq!(state.model, "gemini-2.5-flash");
    assert_eq!(state.service_tier.as_deref(), Some("standard"));
    assert_eq!(state.reason.as_deref(), Some("STOP"));
    assert!(state.usage.is_some());
    let frame = take_frame(&mut state);
    assert_eq!(frame.id, "chatcmpl-oracle");
    assert_eq!(frame.model, "gemini-2.5-flash");
    assert_eq!(frame.service_tier.as_deref(), Some("standard"));
    assert_eq!(frame.object, "chat.completion.chunk");
    let parsed = frame
        .choices
        .first()
        .expect("the projected frame carries a choice");
    assert_eq!(parsed.delta.role.as_deref(), Some("assistant"));
    assert_eq!(parsed.delta.content.as_deref(), Some("hello"));
    assert_eq!(parsed.finish_reason, None);
}

#[test]
fn an_empty_content_delta_writes_no_frame() {
    let mut state = state();
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                content: Some(String::new()),
                role: None,
                reasoning_content: None,
                tool_calls: None,
                function_call: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        None,
    ));
    assert!(state.pending.is_empty());
}

#[test]
fn an_empty_reasoning_delta_writes_no_frame() {
    let mut state = state();
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                reasoning_content: Some(String::new()),
                role: None,
                content: None,
                tool_calls: None,
                function_call: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        None,
    ));
    assert!(state.pending.is_empty());
}

#[test]
fn an_empty_tool_call_list_writes_no_frame() {
    let mut state = state();
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                tool_calls: Some(Vec::new()),
                role: None,
                content: None,
                reasoning_content: None,
                function_call: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        None,
    ));
    assert!(state.pending.is_empty());
}

#[test]
fn a_reasoning_delta_alone_writes_a_frame() {
    let mut state = state();
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                reasoning_content: Some(String::from("thinking")),
                role: None,
                content: None,
                tool_calls: None,
                function_call: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        None,
    ));
    let frame = take_frame(&mut state);
    let parsed = frame
        .choices
        .first()
        .expect("the reasoning frame carries a choice");
    assert_eq!(parsed.delta.reasoning_content.as_deref(), Some("thinking"));
    assert_eq!(parsed.delta.content, None);
}

#[test]
fn a_tool_call_delta_writes_the_wire_tool_call() {
    let mut state = state();
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                tool_calls: Some(vec![gemini_tool_call()]),
                role: None,
                content: None,
                reasoning_content: None,
                function_call: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        None,
    ));
    let frame = take_frame(&mut state);
    let parsed = frame
        .choices
        .first()
        .expect("the tool frame carries a choice");
    assert_eq!(parsed.delta.tool_calls, Some(vec![openai_tool_call()]));
}

#[test]
fn a_function_call_delta_writes_the_wire_function() {
    let mut state = state();
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                function_call: Some(gemini_function()),
                role: None,
                content: None,
                reasoning_content: None,
                tool_calls: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        None,
    ));
    let frame = take_frame(&mut state);
    let parsed = frame
        .choices
        .first()
        .expect("the function frame carries a choice");
    assert_eq!(parsed.delta.function_call, Some(openai_function()));
}

#[test]
fn only_the_first_frame_carries_the_role() {
    let mut state = state();
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                content: Some(String::from("one")),
                role: None,
                reasoning_content: None,
                tool_calls: None,
                function_call: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        None,
    ));
    state.project(chunk(
        vec![choice(
            GeminiDelta {
                content: Some(String::from("two")),
                role: None,
                reasoning_content: None,
                tool_calls: None,
                function_call: None,
                images: None,
                annotations: None,
                provider_specific_fields: None,
            },
            "STOP",
        )],
        None,
    ));
    let first = take_frame(&mut state);
    let second = take_frame(&mut state);
    assert_eq!(
        first
            .choices
            .first()
            .expect("the first frame carries a choice")
            .delta
            .role
            .as_deref(),
        Some("assistant")
    );
    assert_eq!(
        second
            .choices
            .first()
            .expect("the second frame carries a choice")
            .delta
            .role,
        None
    );
}

#[tokio::test]
async fn next_frame_returns_a_pending_frame_before_the_source() {
    let mut state = state();
    state.push(Vec::new(), None);
    let written = state
        .next_frame()
        .await
        .expect("a pending frame answers")
        .expect("the frame encodes");
    assert!(written.starts_with(b"data: "));
    assert!(written.ends_with(b"\n\n"));
}

#[tokio::test]
async fn a_failed_source_ends_the_stream_with_its_typed_failure() {
    let mut state = state();
    let failure = state.next_frame().await.expect("the failure is a frame");
    let Err(failure) = failure else {
        panic!("the failed source answers a failure");
    };
    // the refused URL reaches the seam as the caller's own refusal, after the transport error is logged
    assert!(matches!(
        failure,
        VertexChatFailure::Rejected {
            status: 400,
            kind: VertexRejection::Refused,
            ..
        }
    ));
    assert!(state.closed);
    assert!(state.next_frame().await.is_none());
}

// a fake response whose content is an empty string contributes no content frame, only the wrapper's stop
#[tokio::test]
async fn an_empty_fake_content_writes_only_the_stop_frame() {
    let response: Json = serde_json::from_str(r#"{"choices":[{"message":{"content":""}}]}"#)
        .expect("the fake response parses");
    let source = ModelResponseIterator::new(response, None).expect("the iterator builds");
    let mut frames = fake(source, "code-bison");
    let only = frames
        .next()
        .await
        .expect("the stop frame answers")
        .expect("the frame encodes");
    let text = String::from_utf8(only).expect("the frame is utf-8");
    let body = text
        .strip_prefix("data: ")
        .and_then(|rest| rest.strip_suffix("\n\n"))
        .expect("the frame is an SSE data line");
    let chunk: Chunk = serde_json::from_str(body).expect("the frame is a chat chunk");
    let choice = chunk
        .choices
        .first()
        .expect("the stop frame carries a choice");
    assert_eq!(choice.delta.content, None);
    assert_eq!(choice.finish_reason.as_deref(), Some("stop"));
    assert!(frames.next().await.is_none());
}

#[test]
fn adopt_keeps_previous_values_for_empty_ones() {
    let mut state = state();
    state.id = String::from("kept-id");
    state.model = String::from("kept-model");
    state.service_tier = Some(String::from("kept-tier"));
    state.adopt(&StreamChunk {
        id: String::new(),
        created: 5,
        model: Some(String::new()),
        choices: Vec::new(),
        usage: None,
        service_tier: None,
        metadata: MetadataExtension::default(),
        traffic_type: None,
        is_finished: false,
    });
    assert_eq!(state.id, "kept-id");
    assert_eq!(state.model, "kept-model");
    assert_eq!(state.service_tier.as_deref(), Some("kept-tier"));
    assert_eq!(state.created, 5);
}

struct TypedFrames {
    items: std::vec::IntoIter<Result<Json, BridgeStreamError>>,
}

#[async_trait::async_trait]
impl TypedChunkStream for TypedFrames {
    async fn next_chunk(&mut self) -> Result<Option<Json>, BridgeStreamError> {
        match self.items.next() {
            Some(Ok(value)) => Ok(Some(value)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }
}

fn typed(items: Vec<Result<Json, BridgeStreamError>>) -> BridgeStream {
    BridgeStream::Typed(Box::new(TypedFrames {
        items: items.into_iter(),
    }))
}

fn frame_json(id: &str) -> Json {
    Json::Object(IndexMap::from([(
        String::from("id"),
        Json::Text(String::from(id)),
    )]))
}

#[tokio::test]
async fn the_bridge_writes_each_typed_value_as_a_data_frame() {
    let stream = typed(vec![
        Ok(frame_json("chatcmpl-1")),
        Ok(frame_json("chatcmpl-2")),
    ]);
    let mut frames = bridge(stream);
    let first = frames
        .next()
        .await
        .expect("a frame answers")
        .expect("the frame encodes");
    assert_eq!(
        String::from_utf8(first).expect("the frame is utf-8"),
        "data: {\"id\":\"chatcmpl-1\"}\n\n"
    );
    let second = frames
        .next()
        .await
        .expect("a second frame answers")
        .expect("the frame encodes");
    assert_eq!(
        String::from_utf8(second).expect("the frame is utf-8"),
        "data: {\"id\":\"chatcmpl-2\"}\n\n"
    );
    assert!(frames.next().await.is_none());
}

// a JSON bridge step keeps the serde source instead of rendering it into a refusal message
#[tokio::test]
async fn a_json_bridge_error_ends_the_stream_with_its_encode_source() {
    let broken = serde_json::from_str::<u8>("x").expect_err("the value is not a number");
    let rendered = broken.to_string();
    let at = (broken.line(), broken.column());
    let stream = typed(vec![Err(BridgeStreamError::Json(broken))]);
    let mut frames = bridge(stream);
    let failure = frames.next().await.expect("the failure is a frame");
    let Err(failure) = failure else {
        panic!("the failed bridge answers a failure");
    };
    let VertexChatFailure::Encode { source } = failure else {
        panic!("a json bridge error keeps its source");
    };
    assert_eq!(source.to_string(), rendered);
    assert_eq!((source.line(), source.column()), at);
    assert!(frames.next().await.is_none());
}

// every other bridge step failure renders as the seam's own refusal
#[tokio::test]
async fn a_failed_bridge_step_ends_the_stream_with_its_typed_failure() {
    let stream = typed(vec![Err(BridgeStreamError::View(
        ChatResponseStreamError::InvalidChunk,
    ))]);
    let mut frames = bridge(stream);
    let failure = frames.next().await.expect("the failure is a frame");
    let Err(failure) = failure else {
        panic!("the failed bridge answers a failure");
    };
    let VertexChatFailure::Rejected {
        status,
        kind,
        message,
    } = failure
    else {
        panic!("the other bridge failures render as a rejection");
    };
    assert_eq!((status, kind), (500, VertexRejection::Body));
    assert_eq!(message, "the provider chunk is not a JSON object");
    assert!(frames.next().await.is_none());
}
