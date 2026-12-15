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
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use rstest::rstest;
use std::time::Duration;
use uuid::Uuid;

#[test]
fn gpt_choice_fields() {
    let response = decode(br#"{"choices":[
        {"index":-1,"finish_details":"max_tokens","flags":["a"],"message":{"role":"user","content":"<reasoning>x</reasoning>y"}},
        {"index":3,"finish_reason":"length","message":{"role":"","tool_calls":[{"custom":null,"function":{"name":"f","arguments":"{}"}}]}},
        {"finish_reason":"stop","message":{"tool_calls":[{"id":"id","function":{"name":"g","arguments":"{}"}}]}}
    ]}"#).unwrap();
    let first = &response.choices[0];
    assert_eq!(first.index, Some(0));
    assert_eq!(first.finish_reason.as_deref(), Some("length"));
    let native = first.provider_specific_fields.as_ref().unwrap();
    assert!(!native.contains_key("index"));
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
        br#"{"choices":[{"enhancements":{"extra":1},"logprobs":{},
        "message":{"role":"assistant","thinking_blocks":[],"reasoning_items":[],"audio":{"id":"a"},"images":[],"annotations":[],
        "tool_calls":[{"id":"one","custom":{"name":"f","input":"text"}}]}}]}"#,
    )
    .unwrap();
    let choice = &response.choices[0];
    let fields = choice.provider_specific_fields.as_ref().unwrap();
    assert_eq!(fields["enhancements"], choice.metadata["enhancements"]);
    assert_eq!(
        serde_json::to_string(&choice.logprobs).unwrap(),
        r#"{"content":null}"#
    );
    assert!(!fields.contains_key("logprobs"));
    assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
    let message = choice.message.as_ref().unwrap();
    let extra = message.provider_specific_fields.as_ref().unwrap();
    assert_eq!(
        extra["thinking_blocks"],
        message.metadata["thinking_blocks"]
    );
    assert_eq!(extra.len(), 1);
    assert_eq!(message.audio.as_ref().unwrap()["id"].as_str(), Some("a"));
    assert!(message.annotations.as_ref().unwrap().is_empty());
    assert!(message.images.as_ref().unwrap().is_empty());
    assert!(!message.metadata.contains_key("reasoning_items"));
    let call = &message.tool_calls.as_ref().unwrap()[0];
    assert_eq!(call.kind.as_deref(), Some("custom"));
    assert_eq!(call.id.as_deref(), Some("one"));
}

#[test]
fn omitted_null_fields() {
    let response = decode(
        br#"{"choices":[{"enhancements":null,"logprobs":null,
        "message":{"role":"assistant","audio":null,"annotations":null,"images":null,
        "thinking_blocks":null,"function_call":null}}]}"#,
    )
    .unwrap();
    let wire = serde_json::to_string(&response.choices[0]).unwrap();
    let expected = r#"{"index":0,"finish_reason":"stop",
        "provider_specific_fields":{"enhancements":null},
        "message":{"role":"assistant","content":null,"tool_calls":null,"function_call":null,
        "provider_specific_fields":{"thinking_blocks":null}}}"#;
    assert_eq!(
        serde_json::from_str::<Object>(&wire).unwrap(),
        serde_json::from_str::<Object>(expected).unwrap()
    );
}

#[rstest]
#[case::absent(r#"{"role":"assistant"}"#, "null")]
#[case::explicit_null(r#"{"role":"assistant","function_call":null}"#, "null")]
#[case::missing_name(
    r#"{"role":"assistant","function_call":{"arguments":"{}"}}"#,
    r#"{"arguments":"{}","name":null}"#
)]
#[case::named(
    r#"{"role":"assistant","function_call":{"name":"f","arguments":"42"}}"#,
    r#"{"arguments":"42","name":"f"}"#
)]
fn legacy_function_calls(#[case] input: &str, #[case] expected: &str) {
    let body = format!(r#"{{"choices":[{{"message":{input}}}]}}"#);
    let response = decode(body.as_bytes()).unwrap();
    assert_eq!(response.choices.len(), 1);
    let converted = response.choices[0].message.as_ref().unwrap();
    assert!(!converted.metadata.contains_key("function_call"));
    let wire = serde_json::to_string(converted).unwrap();
    let message: Object = serde_json::from_str(&wire).unwrap();
    assert!(message.contains_key("function_call"));
    assert_eq!(
        message["function_call"],
        serde_json::from_str::<Json>(expected).unwrap()
    );
    assert_eq!(message["provider_specific_fields"], Json::Null);
}

#[test]
fn image_positions() {
    let response = decode(
        br#"{"choices":[{"message":{"role":"assistant","images":[
        {"type":"image_url","index":7,"image_url":{"url":"a","detail":"low"}},
        {"type":"image_url","image_url":{"url":"b"}}
    ]}}]}"#,
    )
    .unwrap();
    let output = serde_json::to_string(&response.choices[0].message).unwrap();
    let message: Object = serde_json::from_str(&output).unwrap();
    let expected = r#"[{"type":"image_url","index":7,"image_url":{"url":"a","detail":"low"}},
        {"type":"image_url","index":1,"image_url":{"url":"b"}}]"#;
    assert_eq!(
        message["images"],
        serde_json::from_str::<Json>(expected).unwrap()
    );
    assert_eq!(message["provider_specific_fields"], Json::Null);
}

#[test]
fn token_logprobs() {
    let response = decode(
        br#"{"choices":[
        {"message":{"role":"assistant"},"logprobs":{"content":[
            {"token":"x","logprob":-0.5,"top_logprobs":null},
            {"token":"y","bytes":[121],"logprob":-1.5,"top_logprobs":[{"token":"y","logprob":-1.5}]}
        ]}}
    ]}"#,
    )
    .unwrap();
    let output = serde_json::to_string(&response.choices[0].logprobs).unwrap();
    let expected = r#"{"content":[
        {"token":"x","logprob":-0.5,"bytes":null,"top_logprobs":[]},
        {"token":"y","bytes":[121],"logprob":-1.5,"top_logprobs":[{"token":"y","bytes":null,"logprob":-1.5}]}
    ]}"#;
    assert_eq!(
        serde_json::from_str::<Object>(&output).unwrap(),
        serde_json::from_str::<Object>(expected).unwrap()
    );
}

#[rstest]
#[case::array(r#"["raw"]"#)]
#[case::text(r#""tokens""#)]
#[case::number("0")]
#[case::boolean("false")]
fn non_object_logprobs(#[case] raw: &str) {
    let body = format!(r#"{{"choices":[{{"message":{{"role":"assistant"}},"logprobs":{raw}}}]}}"#);
    let response = decode(body.as_bytes()).unwrap();
    let output = serde_json::to_string(&response.choices[0].logprobs).unwrap();
    assert_eq!(output, raw);
}

#[rstest]
#[case::with_choices(r#"{"error":{"code":400,"message":"bad"},"choices":[]}"#, 400, "bad")]
#[case::message_only(r#"{"error":{"message":"failed"}}"#, 422, "failed")]
#[case::code_only(r#"{"error":{"code":429}}"#, 429, "Error in response object")]
#[case::zero_code(r#"{"error":{"code":0,"message":""}}"#, 0, "")]
#[case::structured_message(
    r#"{"error":{"message":{"reason":"bad"}}}"#,
    422,
    r#"{"reason": "bad"}"#
)]
#[case::text(r#"{"error":"failed"}"#, 422, "Error in response object")]
#[case::boolean(r#"{"error":false}"#, 422, "Error in response object")]
fn response_errors_precede_choices(
    #[case] body: &str,
    #[case] status: u16,
    #[case] expected: &str,
) {
    let ReplyError::Response {
        status_code,
        message,
    } = decode(body.as_bytes()).unwrap_err()
    else {
        panic!("expected response object error for {body}");
    };
    assert_eq!(status_code, status);
    assert_eq!(message, expected);
}

#[rstest]
#[case::explicit_null("null")]
#[case::empty_text(r#""""#)]
#[case::empty_object("{}")]
#[case::blank_fields(r#"{"code":null,"message":""}"#)]
fn empty_error_allows_choices(#[case] error: &str) {
    let body = format!(r#"{{"error":{error},"choices":[{{"message":{{"content":"ok"}}}}]}}"#);
    let response = decode(body.as_bytes()).unwrap();
    let message = response.choices[0].message.as_ref().unwrap();
    assert_eq!(message.content.as_deref(), Some("ok"));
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

#[test]
fn parallel_tool_uses() {
    let reply = decode(br#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","tool_calls":[
        {"id":"before","type":"function","function":{"name":"keep","arguments":"{}"}},
        {"id":"bundle","type":"function","function":{"name":"multi_tool_use.parallel","arguments":"{\"tool_uses\":[{\"recipient_name\":\"functions.weather\",\"parameters\":{\"city\":\"Roma\"}},{\"recipient_name\":\"time\",\"parameters\":{\"zone\":\"UTC\",\"offset\":0}}]}"}},
        {"id":"after","type":"custom","custom":{"name":"free","input":"a"}}
    ]}}]}"#).unwrap();
    let choice = &reply.choices[0];
    assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
    let calls = choice
        .message
        .as_ref()
        .unwrap()
        .tool_calls
        .as_ref()
        .unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].id.as_deref(), Some("before"));
    assert_eq!(calls[1].id.as_deref(), Some("bundle_0"));
    assert_eq!(calls[1].kind.as_deref(), Some("function"));
    let weather = calls[1].function.as_ref().unwrap();
    assert_eq!(weather.name.as_deref(), Some("weather"));
    assert_eq!(weather.arguments, r#"{"city": "Roma"}"#);
    assert_eq!(calls[2].id.as_deref(), Some("bundle_1"));
    let time = calls[2].function.as_ref().unwrap();
    assert_eq!(time.name.as_deref(), Some("time"));
    assert_eq!(time.arguments, r#"{"zone": "UTC", "offset": 0}"#);
    assert_eq!(calls[3].id.as_deref(), Some("after"));
}

#[test]
fn invalid_arguments_cancel_parallel_repair() {
    let reply = decode(br#"{"choices":[{"message":{"tool_calls":[
        {"id":"bundle","function":{"name":"multi_tool_use.parallel","arguments":"{\"tool_uses\":[{\"recipient_name\":\"functions.f\",\"parameters\":{}}]}"}},
        {"id":"raw","function":{"name":"ordinary","arguments":"not JSON"}}
    ]}}]}"#).unwrap();
    let calls = reply.choices[0]
        .message
        .as_ref()
        .unwrap()
        .tool_calls
        .as_ref()
        .unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id.as_deref(), Some("bundle"));
    assert_eq!(calls[1].kind.as_deref(), Some("function"));
}

#[test]
fn empty_parallel_calls_keep_the_wrapper() {
    let reply = decode(br#"{"choices":[{"message":{"tool_calls":[
        {"id":"bundle","function":{"name":"multi_tool_use.parallel","arguments":"{\"tool_uses\":[]}"}}
    ]}}]}"#).unwrap();
    let calls = reply.choices[0]
        .message
        .as_ref()
        .unwrap()
        .tool_calls
        .as_ref()
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id.as_deref(), Some("bundle"));
    assert!(matches!(
        decode(
            br#"{"choices":[{"message":{"tool_calls":[
        {"id":"bundle","function":{"name":"multi_tool_use.parallel","arguments":"{}"}}
    ]}}]}"#
        ),
        Err(ReplyError::Shape(_))
    ));
}
