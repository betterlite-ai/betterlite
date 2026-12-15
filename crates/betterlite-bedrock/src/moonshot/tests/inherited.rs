use super::super::reply::{Reply, ReplyError, transform_response};
use betterlite_logging::logging_pre_post::args::RawBody;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::decisions::Json as LogValue;
use betterlite_openai::chat_choices::reply::ResponseReply;
use betterlite_openai::compatible_wire::LogInput;
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use std::time::Duration;
use uuid::Uuid;

#[test]
fn gpt_choice_fields() {
    let response = decode(br#"{"choices":[
        {"finish_details":"max_tokens","flags":["a"],"message":{"role":"user","content":"<reasoning>x</reasoning>y"}},
        {"index":3,"finish_reason":"length","message":{"role":"","tool_calls":[{"function":{"name":"f","arguments":"{}"}}]}},
        {"finish_reason":"stop","message":{"tool_calls":[{"id":"id","function":{"name":"g","arguments":"{}"}}]}}
    ]}"#).unwrap();
    let first = &response.choices[0];
    assert_eq!(first.index, Some(0));
    assert_eq!(first.finish_reason.as_deref(), Some("length"));
    let native = first.provider_specific_fields.as_ref().unwrap();
    assert_eq!(
        first.message.as_ref().unwrap().role.as_deref(),
        Some("user")
    );
    assert_eq!(
        native["flags"],
        Json::List(vec![Json::Text("a".to_owned())])
    );
    assert_eq!(native["finish_details"].as_str(), Some("max_tokens"));
    assert_eq!(native["native_finish_reason"].as_str(), Some("max_tokens"));
    let other = &response.choices[1];
    assert_eq!(other.index, Some(1));
    assert_eq!(other.finish_reason.as_deref(), Some("length"));
    assert_eq!(
        response.choices[2].finish_reason.as_deref(),
        Some("tool_calls")
    );
    let message = other.message.as_ref().unwrap();
    assert_eq!(message.role.as_deref(), Some("assistant"));
    let tool = &message.tool_calls.as_ref().unwrap()[0];
    assert_eq!(tool.id, Some(Uuid::nil().to_string()));
    assert_eq!(tool.kind.as_deref(), Some("function"));
}

#[test]
fn gpt_finish_fallbacks() {
    let response = decode(
        br#"{"choices":[
        {"finish_reason":"stop","finish_details":"length","message":{"tool_calls":[]}},
        {"finish_details":"","message":{"role":"assistant","content":"ok"}}
    ]}"#,
    )
    .unwrap();
    let first = &response.choices[0];
    assert_eq!(first.finish_reason.as_deref(), Some("stop"));
    assert!(first.message.as_ref().unwrap().tool_calls.is_none());
    let fallback = &response.choices[1];
    assert_eq!(fallback.finish_reason.as_deref(), Some("stop"));
    assert_eq!(fallback.provider_specific_fields.as_ref().unwrap().len(), 1);
}

#[test]
fn gpt_standard_metadata() {
    let response = decode(
        br#"{"choices":[{"enhancements":{"extra":1},"logprobs":{"content":[]},
        "message":{"role":"assistant","thinking_blocks":[],"audio":{"id":"a"},"images":[],
        "tool_calls":[{"id":"one","custom":{"name":"f","input":"text"}}]}}]}"#,
    )
    .unwrap();
    let choice = &response.choices[0];
    let fields = choice.provider_specific_fields.as_ref().unwrap();
    assert_eq!(fields["enhancements"], choice.metadata["enhancements"]);
    assert!(choice.logprobs.is_some());
    assert!(!fields.contains_key("logprobs"));
    assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
    let message = choice.message.as_ref().unwrap();
    let extra = message.provider_specific_fields.as_ref().unwrap();
    assert_eq!(
        extra["thinking_blocks"],
        message.metadata["thinking_blocks"]
    );
    assert_eq!(extra.len(), 1);
    assert!(message.metadata.contains_key("audio"));
    assert!(message.metadata.contains_key("images"));
    let call = &message.tool_calls.as_ref().unwrap()[0];
    assert_eq!(call.kind.as_deref(), Some("custom"));
    assert_eq!(call.id.as_deref(), Some("one"));
}

#[test]
fn gpt_provider_fields() {
    let response = decode(br#"{"choices":[
        {"flags":["a"],"message":{"role":"assistant","content":"plain","reasoning":"why","custom":"v","provider_specific_fields":{"stored":true,"custom":"old"}}},
        {"message":{"role":null,"content":"<think>prior</think>text"}},
        {"message":{"role":"user","content":"raw","reasoning_content":null,"reasoning":"ignored"}}
    ]}"#).unwrap();
    let first = &response.choices[0];
    let message = first.message.as_ref().unwrap();
    assert_eq!(message.reasoning_content.as_deref(), Some("why"));
    let extra = message.provider_specific_fields.as_ref().unwrap();
    assert_eq!(extra["stored"], Json::Bool(true));
    assert_eq!(extra["custom"].as_str(), Some("v"));
    assert_eq!(extra["reasoning"].as_str(), Some("why"));
    let wire = serde_json::to_string(first).unwrap();
    assert_eq!(wire.matches(r#""flags":"#).count(), 1);
    assert_eq!(wire.matches(r#""custom":"#).count(), 1);
    let parsed = response.choices[1].message.as_ref().unwrap();
    assert_eq!(parsed.role.as_deref(), Some("assistant"));
    assert_eq!(parsed.reasoning_content.as_deref(), Some("prior"));
    assert_eq!(parsed.content.as_deref(), Some("text"));
    assert_eq!(
        response.choices[2]
            .message
            .as_ref()
            .unwrap()
            .reasoning_content,
        None
    );
}

fn logging_fixture() -> (Redactor, LoggingState) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let init = serde_json::from_str(
        r#"{
        "model":"kimi","call_type":"completion","start_time":"2026-01-01T00:00:00+00:00",
        "litellm_call_id":"call","function_id":"fn","litellm_trace_id":"trace"
    }"#,
    )
    .unwrap();
    let correlation = CorrelationSetup {
        context: &mut CorrelationContext::default(),
        settings: CorrelationSettings::default(),
    };
    let state = LoggingState::new(
        init,
        correlation,
        &redactor,
        || String::from("trace"),
        Duration::default,
    )
    .unwrap();
    (redactor, state)
}

pub(super) fn decode(bytes: &[u8]) -> Result<Reply, ReplyError> {
    let (redactor, mut state) = logging_fixture();
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: state.start_time,
    };
    let raw = ResponseReply {
        status: 429,
        headers: &Headers::new(),
        body: bytes,
    };
    let input = LogInput {
        messages: LogValue::List(Vec::new()),
        data: RawBody::Object(IndexMap::new()),
    };
    transform_response(
        &raw,
        &mut LogContext {
            state: &mut state,
            env: &env,
        },
        input,
        Uuid::nil,
    )
}
