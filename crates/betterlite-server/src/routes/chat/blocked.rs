use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::chat::ChatRequest;
use serde::Serialize;
use uuid::Uuid;

use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::CallContext;
use super::call_hooks::failure::{REJECTED_PREFIX, RaisedAt, exception_response, hook_exception};
use super::failure::internal_failure;

// what chat_completion's guardrail branches put in place of the model's answer
struct Block {
    text: String,
    model: Option<String>,
    finish_reason: &'static str,
    usage: JsonValue,
    stream_status: StatusCode,
}

// litellm.ModelResponse() as the branches fill it
#[derive(Serialize)]
struct BlockedChat<'block> {
    id: &'block str,
    created: u64,
    model: Option<&'block str>,
    object: &'static str,
    system_fingerprint: Option<&'static str>,
    choices: [BlockedChoice<'block>; 1],
    // a post-call block reports the usage the blocked answer carried, so it passes through as the provider wrote it
    usage: &'block JsonValue,
}

#[derive(Serialize)]
struct BlockedChoice<'block> {
    finish_reason: &'static str,
    index: u32,
    message: BlockedMessage<'block>,
}

#[derive(Serialize)]
struct BlockedMessage<'block> {
    content: &'block str,
    role: &'static str,
    tool_calls: Option<&'static str>,
    function_call: Option<&'static str>,
    provider_specific_fields: Option<&'static str>,
}

// a chunk CustomStreamWrapper makes of ModelResponseIterator(convert_to_delta=True)
#[derive(Serialize)]
struct BlockedChunk<'block> {
    id: &'block str,
    created: u64,
    model: &'block str,
    object: &'static str,
    choices: [ChunkChoice<'block>; 1],
}

#[derive(Serialize)]
struct ChunkChoice<'block> {
    #[serde(skip_serializing_if = "Option::is_none")]
    finish_reason: Option<&'static str>,
    index: u32,
    delta: ChunkDelta<'block>,
}

#[derive(Serialize)]
struct ChunkDelta<'block> {
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'block str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
}

// what a guardrail's chat answer reads off the request: the model it asked for and whether it streams
#[derive(Clone, Copy)]
pub(super) struct Asked<'request> {
    pub(super) model: Option<&'request str>,
    pub(super) stream: bool,
}

impl<'request> From<&'request ChatRequest> for Asked<'request> {
    fn from(request: &'request ChatRequest) -> Self {
        Self {
            model: request.model.as_deref(),
            stream: request.stream,
        }
    }
}

// chat_completion's ModifyResponseException and RejectedRequestError branches answer the block as a chat completion; any other hook error goes through _handle_llm_api_exception
pub(super) fn hook_answer(
    error: ProxyHookError,
    request: Asked<'_>,
    call: &CallContext<'_>,
) -> Response {
    let block = match guardrail_block(error) {
        Ok(block) => block,
        Err(other) => {
            let raised = hook_exception(other, RaisedAt::Handler);
            return exception_response(&raised, Some(call.id), call.include_in_body);
        }
    };
    let (id, created) = stamp();
    if request.stream {
        // the RejectedRequestError stream names the model the request asked for
        let model = block.model.as_deref().or(request.model);
        return streamed(
            &block,
            model.unwrap_or_default(),
            (id.as_str(), created),
            call,
        );
    }
    Json(BlockedChat {
        id: &id,
        created,
        model: block.model.as_deref(),
        object: "chat.completion",
        system_fingerprint: None,
        choices: [BlockedChoice {
            finish_reason: block.finish_reason,
            index: 0_u32,
            message: BlockedMessage {
                content: &block.text,
                role: "assistant",
                tool_calls: None,
                function_call: None,
                provider_specific_fields: None,
            },
        }],
        usage: &block.usage,
    })
    .into_response()
}

fn guardrail_block(error: ProxyHookError) -> Result<Block, ProxyHookError> {
    match error {
        ProxyHookError::ModifyResponse(modified) => Ok(Block {
            usage: blocked_usage(modified.original_response.as_ref()),
            text: modified.message,
            model: Some(modified.model),
            finish_reason: "content_filter",
            stream_status: StatusCode::OK,
        }),
        ProxyHookError::RejectedRequest { message, .. } => Ok(Block {
            text: format!("{REJECTED_PREFIX}{message}"),
            model: None,
            finish_reason: "stop",
            usage: blocked_usage(None),
            stream_status: StatusCode::BAD_REQUEST,
        }),
        other @ (ProxyHookError::Http { .. }
        | ProxyHookError::Proxy(_)
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_)) => Err(other),
    }
}

// the stream wrapper sends the text with the assistant role, then an empty delta that finishes with stop, then [DONE]
fn streamed(
    block: &Block,
    model: &str,
    (id, created): (&str, u64),
    call: &CallContext<'_>,
) -> Response {
    let content = BlockedChunk {
        id,
        created,
        model,
        object: "chat.completion.chunk",
        choices: [ChunkChoice {
            finish_reason: None,
            index: 0_u32,
            delta: ChunkDelta {
                content: Some(&block.text),
                role: Some("assistant"),
            },
        }],
    };
    let finish = BlockedChunk {
        choices: [ChunkChoice {
            finish_reason: Some("stop"),
            index: 0_u32,
            delta: ChunkDelta {
                content: None,
                role: None,
            },
        }],
        ..content
    };
    let frames = serde_json::to_string(&content).and_then(|first| {
        serde_json::to_string(&finish)
            .map(|last| format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n"))
    });
    match frames {
        Ok(body) => {
            // StreamingResponse adds the charset to its media type, as stream_headers does for the relayed stream
            let media_type = HeaderValue::from_static("text/event-stream; charset=utf-8");
            let event_stream = [(CONTENT_TYPE, media_type)];
            (block.stream_status, event_stream, body).into_response()
        }
        Err(error) => internal_failure(&error.to_string(), call, None),
    }
}

// a synthetic block's id and created time, as litellm.ModelResponse() stamps them
pub(crate) fn stamp() -> (String, u64) {
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0_u64, |elapsed| elapsed.as_secs());
    (format!("chatcmpl-{}", Uuid::new_v4()), created)
}

// _blocked_response_usage: the blocked answer's own usage when it has one, else zero, as a pre-call block never reached the model
pub(crate) fn blocked_usage(original: Option<&JsonValue>) -> JsonValue {
    match original.and_then(|response| response.get("usage")) {
        Some(usage @ JsonValue::Object(_)) => usage.clone(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => {
            let zero = JsonValue::from(0_u64);
            JsonValue::Object(
                [
                    (String::from("prompt_tokens"), zero.clone()),
                    (String::from("completion_tokens"), zero.clone()),
                    (String::from("total_tokens"), zero),
                    // litellm.Usage dumps its two token detail fields as null
                    (String::from("completion_tokens_details"), JsonValue::Null),
                    (String::from("prompt_tokens_details"), JsonValue::Null),
                ]
                .into_iter()
                .collect(),
            )
        }
    }
}
