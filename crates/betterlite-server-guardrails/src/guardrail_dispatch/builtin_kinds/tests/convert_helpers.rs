use super::super::{bedrock_assembly, bedrock_blocks, bedrock_convert, bedrock_stream};
use crate::guardrails::unified_chat::stamps::StampSource as _;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use betterlite_bedrock::guardrail_hooks::chunks::StreamChunk;
use betterlite_bedrock::guardrail_hooks::errors::{
    BlockedChat, BlockedMessage, HookFailure, ModifyFailure,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_guardrails::anthropic_sse::is_raw_sse_stream::is_raw_sse_stream;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_message_scope::Object;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CHAT_FIRST: &str = r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"}}]}"#;
const CHAT_STOP: &str = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
const ANTHROPIC_FRAMES: [&str; 9] = [
    r#"{"type":"message_start","message":{"id":"msg-1","type":"message","role":"assistant","model":"claude","usage":{"input_tokens":10,"output_tokens":1}}}"#,
    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"raw hello"}}"#,
    r#"{"type":"content_block_stop","index":0}"#,
    r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"shell","input":{}}}"#,
    r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls\"}"}}"#,
    r#"{"type":"content_block_stop","index":1}"#,
    r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
    r#"{"type":"message_stop"}"#,
];

struct FixedInvocationClock;

impl InvocationClock for FixedInvocationClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(1_700_000_000))
            .unwrap()
    }
}

fn frames_text(frames: &[Vec<u8>]) -> String {
    frames
        .iter()
        .map(|frame| std::str::from_utf8(frame).unwrap())
        .collect()
}

fn failure_context() -> (GuardrailBase, Object) {
    let settings = GuardrailSettings {
        guardrail_name: Some("bedrock-test".to_owned()),
        supported_event_hooks: None,
        event_hook: None,
        default_on: false,
        mask_request_content: false,
        mask_response_content: false,
        violation_message_template: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
        on_sensitive_data: None,
        sensitive_data_route_to_model: None,
        sticky_session_routing: true,
        run_in_parallel: false,
        scan_raw_request: false,
        only_scan_new_messages: false,
        timeout: None,
        switches: GuardrailSwitches {
            use_native_during_call_hook: false,
            use_native_lifecycle_hooks: false,
            records_own_information: false,
            uses_apply_guardrail_interface: false,
            deny_text_on_error: false,
        },
    };
    let base = GuardrailBase::new(settings, false).unwrap();
    let request = BTreeMap::from([(
        "model".to_owned(),
        GuardrailValue::Text("request-model".to_owned()),
    )]);
    (base, request)
}

fn assert_response_conversion() {
    let view: GuardrailValue = serde_json::from_str(
        r#"{"id":"chatcmpl-helper","model":"model-helper","choices":[{"message":{"content":"assembled text"},"finish_reason":"stop"}]}"#,
    )
    .unwrap();
    assert_eq!(
        bedrock_convert::convert::<ResponseRecord, _>(&view)
            .unwrap()
            .id,
        "chatcmpl-helper"
    );
    assert_eq!(
        bedrock_assembly::model_response_text_of(&view),
        "assembled text"
    );
}

fn assert_modify_conversion() {
    let (base, request) = failure_context();
    let failure = bedrock_convert::hook_to_guardrail(
        HookFailure::ModifyResponse(Box::new(ModifyFailure {
            message: "blocked".to_owned(),
            model: None,
            original_response: Some(GuardrailValue::Text("original".to_owned())),
        })),
        &base,
        &request,
    );
    let GuardrailFailure::ModifyResponse(info) = failure else {
        panic!("a modify failure stays a modify response");
    };
    assert_eq!(info.model, "request-model");
    assert_eq!(info.guardrail_name.as_deref(), Some("bedrock-test"));
    assert_eq!(
        info.original_response,
        Some(GuardrailValue::Text("original".to_owned()))
    );
}

fn assert_status_conversion() {
    let (base, request) = failure_context();
    assert!(matches!(
        bedrock_convert::guardrail_to_hook(GuardrailFailure::Http {
            status: 429,
            detail: "retry".to_owned(),
        }),
        HookFailure::Rejected { status: 429, detail: GuardrailValue::Text(detail) } if detail == "retry"
    ));
    let object = GuardrailValue::Object(BTreeMap::from([(
        "message".to_owned(),
        GuardrailValue::Text("invalid request".to_owned()),
    )]));
    assert!(matches!(
        bedrock_convert::hook_to_guardrail(
            HookFailure::Rejected { status: 422, detail: object },
            &base,
            &request,
        ),
        GuardrailFailure::HttpObject { status: 422, detail } if detail.contains_key("message")
    ));
    assert!(matches!(
        bedrock_convert::hook_to_guardrail(
            HookFailure::Failed { message: "transport failed".to_owned() },
            &base,
            &request,
        ),
        GuardrailFailure::Http { status: 500, detail } if detail == "transport failed"
    ));
}

fn assert_time_and_chunk_conversion() {
    let after = UNIX_EPOCH.checked_add(Duration::from_secs(41)).unwrap();
    assert_eq!(bedrock_convert::epoch_seconds(after), 41_i64);
    let before = UNIX_EPOCH.checked_sub(Duration::from_secs(1)).unwrap();
    assert_eq!(bedrock_convert::epoch_seconds(before), 0_i64);
    let json = GuardrailValue::Text("chunk".to_owned());
    let round_trip =
        bedrock_convert::item_chunk(bedrock_convert::chunk_item(StreamChunk::Json(json.clone())));
    assert_eq!(round_trip, StreamChunk::Json(json));
    let bytes = vec![1_u8, 2_u8];
    let bytes_trip = bedrock_convert::item_chunk(bedrock_convert::chunk_item(StreamChunk::Bytes(
        bytes.clone(),
    )));
    assert_eq!(bytes_trip, StreamChunk::Bytes(bytes));
}

#[test]
fn builtin_bedrock_conversion_helpers_keep_wire_shapes_and_time() {
    assert_response_conversion();
    assert_modify_conversion();
    assert_status_conversion();
    assert_time_and_chunk_conversion();
}

fn chat_chunks() -> Vec<StreamChunk> {
    vec![
        StreamChunk::Json(serde_json::from_str(CHAT_FIRST).unwrap()),
        StreamChunk::Json(serde_json::from_str(CHAT_STOP).unwrap()),
    ]
}

async fn assert_chat_replay() {
    let chunks = chat_chunks();
    let assembled = bedrock_assembly::assemble(&chunks, false, 1_700_000_000)
        .await
        .unwrap();
    assert_eq!(
        bedrock_assembly::model_response_text_of(&assembled),
        "hello"
    );
    let replayed = bedrock_assembly::reassemble_sse(&assembled).unwrap();
    assert!(frames_text(&replayed).contains("hello"));
    let items = chunks
        .iter()
        .cloned()
        .map(bedrock_convert::chunk_item)
        .collect::<Vec<_>>();
    assert!(!is_raw_sse_stream(&items));
}

fn assert_request_routes() {
    let direct = BTreeMap::from([(
        "request_route".to_owned(),
        GuardrailValue::Text("/v1/messages".to_owned()),
    )]);
    assert_eq!(
        bedrock_stream::request_route_of(&direct),
        Some("/v1/messages".to_owned())
    );
    let nested = BTreeMap::from([(
        "litellm_metadata".to_owned(),
        GuardrailValue::Object(BTreeMap::from([(
            "user_api_key_request_route".to_owned(),
            GuardrailValue::Text("/v1/chat/completions".to_owned()),
        )])),
    )]);
    assert_eq!(
        bedrock_stream::request_route_of(&nested),
        Some("/v1/chat/completions".to_owned())
    );
    assert_eq!(bedrock_stream::request_route_of(&BTreeMap::new()), None);
}

fn assert_shell_tool_call(view: &Object) {
    let Some(GuardrailValue::Array(choices)) = view.get("choices") else {
        panic!("the assembled stream has choices");
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        panic!("the assembled stream has a choice");
    };
    assert_eq!(
        choice.get("finish_reason"),
        Some(&GuardrailValue::Text("tool_calls".to_owned()))
    );
    let Some(GuardrailValue::Object(message)) = choice.get("message") else {
        panic!("the choice has a message");
    };
    let Some(GuardrailValue::Array(calls)) = message.get("tool_calls") else {
        panic!("the message has tool calls");
    };
    let Some(GuardrailValue::Object(call)) = calls.first() else {
        panic!("the message has a tool call");
    };
    let Some(GuardrailValue::Object(function)) = call.get("function") else {
        panic!("the tool call has a function");
    };
    assert_eq!(
        function.get("name"),
        Some(&GuardrailValue::Text("shell".to_owned()))
    );
}

async fn assert_anthropic_assembly() {
    let body = ANTHROPIC_FRAMES
        .into_iter()
        .map(|frame| ["data: ", frame, "\n\n"].concat())
        .collect::<String>();
    let chunks = vec![StreamChunk::Bytes(body.into_bytes())];
    let items = chunks
        .iter()
        .cloned()
        .map(bedrock_convert::chunk_item)
        .collect::<Vec<_>>();
    assert!(is_raw_sse_stream(&items));
    let assembled = bedrock_assembly::assemble(&chunks, true, 1_700_000_000)
        .await
        .unwrap();
    assert_eq!(
        bedrock_assembly::model_response_text_of(&assembled),
        "raw hello"
    );
    let GuardrailValue::Object(view) = &assembled else {
        panic!("an assembled stream is a JSON object");
    };
    assert_eq!(
        view.get("id"),
        Some(&GuardrailValue::Text("msg-1".to_owned()))
    );
    assert_eq!(
        view.get("model"),
        Some(&GuardrailValue::Text("claude".to_owned()))
    );
    assert_shell_tool_call(view);
    assert!(matches!(
        view.get("usage"),
        Some(GuardrailValue::Object(usage)) if usage.contains_key("completion_tokens")
    ));
}

#[tokio::test]
async fn builtin_bedrock_stream_helpers_assemble_and_replay_chat_and_anthropic_sse() {
    assert_chat_replay().await;
    assert_request_routes();
    assert_anthropic_assembly().await;
    let frames = bedrock_assembly::error_frames("blocked after headers");
    let Some(StreamChunk::Bytes(bytes)) = frames.first() else {
        panic!("the error frame is raw bytes");
    };
    assert!(
        std::str::from_utf8(bytes)
            .unwrap()
            .contains("blocked after headers")
    );
}

fn assert_blocked_chat() {
    let chat = BlockedChat {
        message: "blocked chat".to_owned(),
        model: Some("gpt-4o".to_owned()),
        usage: Some(GuardrailValue::Object(BTreeMap::from([(
            "completion_tokens".to_owned(),
            GuardrailValue::SignedInteger(3),
        )]))),
    };
    let chunks = bedrock_blocks::block_chat_chunks(&chat, &FixedInvocationClock).unwrap();
    let Some(StreamChunk::Json(GuardrailValue::Object(chunk))) = chunks.first() else {
        panic!("a blocked chat produces a JSON stream chunk");
    };
    assert_eq!(
        chunk.get("created"),
        Some(&GuardrailValue::SignedInteger(1_700_000_000))
    );
    assert_eq!(chunk.get("usage"), chat.usage.as_ref());
    let Some(GuardrailValue::Array(choices)) = chunk.get("choices") else {
        panic!("the blocked chunk has choices");
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        panic!("the blocked chunk has a choice");
    };
    assert_eq!(
        choice.get("finish_reason"),
        Some(&GuardrailValue::Text("content_filter".to_owned()))
    );
    let Some(GuardrailValue::Object(delta)) = choice.get("delta") else {
        panic!("the blocked choice has a delta");
    };
    assert_eq!(
        delta.get("content"),
        Some(&GuardrailValue::Text("blocked chat".to_owned()))
    );
}

fn assert_blocked_message() {
    let original = GuardrailValue::Object(BTreeMap::from([(
        "id".to_owned(),
        GuardrailValue::Text("msg-original".to_owned()),
    )]));
    let blocked = BlockedMessage {
        message: "blocked message".to_owned(),
        model: "claude".to_owned(),
        original_response: original,
    };
    let frames = bedrock_blocks::block_sse_chunks(&blocked).unwrap();
    let joined = frames_text(&frames);
    assert!(joined.contains("blocked message"));
    assert!(joined.contains("\"msg_"));
    assert!(!joined.contains("msg-original"));
    let again = bedrock_blocks::block_sse_chunks(&blocked).unwrap();
    assert_ne!(frames, again);
}

#[test]
fn builtin_bedrock_block_helpers_preserve_block_message_usage_and_time() {
    assert_blocked_chat();
    assert_blocked_message();
}

#[test]
fn builtin_bedrock_runtime_adapter_stamps_unique_response_ids() {
    let adapters = bedrock_stream::RuntimeAdapters {
        clock: Arc::new(FixedInvocationClock),
    };
    let first = adapters.stamp();
    let second = adapters.stamp();
    assert!(first.response_id.starts_with("chatcmpl-"));
    assert!(first.message_id.starts_with("msg_"));
    assert_eq!(first.created_at, 1_700_000_000);
    assert_ne!(first.response_id, second.response_id);
}
