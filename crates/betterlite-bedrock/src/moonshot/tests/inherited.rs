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
        {"finish_reason":"max_tokens","provider_specific_fields":{"kept":true},"message":{"content":"<reasoning>x</reasoning>y"}},
        {"index":3,"message":{"tool_calls":[{"function":{"name":"f","arguments":"{}"}}]}}
    ]}"#).unwrap();
    let first = &response.choices[0];
    assert_eq!(first.index, Some(0));
    assert_eq!(first.finish_reason.as_deref(), Some("length"));
    let native = first.provider_specific_fields.as_ref().unwrap();
    assert_eq!(native["kept"], Json::Bool(true));
    assert_eq!(native["native_finish_reason"].as_str(), Some("max_tokens"));
    let other = &response.choices[1];
    assert_eq!(other.index, Some(3));
    assert_eq!(other.finish_reason.as_deref(), Some("tool_calls"));
    let message = other.message.as_ref().unwrap();
    assert_eq!(message.role.as_deref(), Some("assistant"));
    let Json::List(calls) = &message.metadata["tool_calls"] else {
        panic!("missing calls")
    };
    let tool = calls[0].as_object().unwrap();
    assert_eq!(tool["id"], Json::Text(Uuid::nil().to_string()));
    assert_eq!(tool["type"].as_str(), Some("function"));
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
