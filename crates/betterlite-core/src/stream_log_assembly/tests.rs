#![cfg(test)]

use std::time::Duration;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::ports::StreamAssembler as _;
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_models::decisions::{Extra, Json};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use serde::Deserialize as _;
use serde_json::{from_str, json, to_value};

use super::{LoggedStreamAssembler, gemini};

#[path = "vertex.rs"]
mod vertex;

const ASSEMBLER: LoggedStreamAssembler = LoggedStreamAssembler {
    chat: ChatStreamAssembler,
    gemini: vertex::transform,
};
const ANTHROPIC: &str = "anthropic_messages";
const BODY: &str = r#"{"id":"msg_body","type":"message","role":"assistant","stop_sequence":null,"model":"claude","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#;
const GOOGLE: &str = r#"{"responseId":"genai","candidates":[{"content":{"role":"model","parts":[{"text":"answer"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5,"trafficType":"ON_DEMAND"}}"#;

fn state(call_type: &str, stream: Option<bool>) -> LoggingState {
    let mut init: LoggingInit = from_str(&format!(
        r#"{{"model":"requested","messages":[],"call_type":"{call_type}",
        "start_time":"2025-01-01T00:00:00Z","litellm_call_id":"call","function_id":"fn"}}"#
    ))
    .unwrap();
    init.stream = stream;
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap(),
        String::new,
        Duration::default,
    )
    .unwrap()
}

fn upstream(text: &str) -> UpstreamResponse {
    let mut headers = HeaderMap::new();
    headers.insert("request-id", HeaderValue::from_static("trace"));
    headers.insert(
        "x-gemini-service-tier",
        HeaderValue::from_static("priority"),
    );
    UpstreamResponse {
        status: 200,
        headers,
        body: text.as_bytes().to_vec(),
    }
}

fn assemble(call_type: &str, raw: &str) -> Option<Json> {
    let result = SuccessResult::Other(from_str(raw).unwrap());
    ASSEMBLER.assemble(&state(call_type, Some(true)), &result, SuccessMode::Async)
}

#[rstest]
#[case::completed("completed", "0.125", "0.125")]
#[case::incomplete("incomplete", r#"{"total_cost":0.25}"#, "0.25")]
#[case::failed("failed", "0", "0")]
fn responses_terminal_cost(#[case] status: &str, #[case] cost: &str, #[case] expected: &str) {
    let event = format!(
        r#"{{"type":"response.{status}","response":{{"id":"resp","usage":{{"input_tokens":2,"output_tokens":3,"total_tokens":5,"cost":{cost}}},"_hidden_params":{{"other":true,"additional_headers":{{"old":"kept","llm_provider-x-litellm-response-cost":9}}}}}}}}"#
    );
    let response = assemble("responses", &event).unwrap();
    let value = to_value(response).unwrap();
    assert_eq!(value["id"], "resp");
    assert_eq!(value["usage"]["prompt_tokens"], 2_i64);
    assert_eq!(value["usage"]["completion_tokens"], 3_i64);
    assert_eq!(value["usage"]["total_tokens"], 5_i64);
    assert!(value["usage"].get("input_tokens").is_none());
    assert_eq!(value["_hidden_params"]["other"], json!(true));
    let headers = &value["_hidden_params"]["additional_headers"];
    assert_eq!(headers["old"], "kept");
    assert_eq!(
        headers["llm_provider-x-litellm-response-cost"].to_string(),
        expected
    );
}

#[rstest]
#[case::absent(r#"{"id":"r"}"#)]
#[case::null(r#"{"usage":null}"#)]
#[case::invalid(r#"{"usage":{"input_tokens":"bad","output_tokens":3}}"#)]
fn responses_preserve_unconverted_usage(#[case] raw: &str) {
    let event = format!(r#"{{"type":"response.completed","response":{raw}}}"#);
    assert_eq!(assemble("responses", &event), Some(from_str(raw).unwrap()));
}

#[rstest]
#[case::null("null")]
#[case::missing_total("{}")]
fn responses_no_cost(#[case] cost: &str) {
    let raw = format!(
        r#"{{"type":"response.completed","response":{{"usage":{{"input_tokens":1,"output_tokens":0,"total_tokens":1,"cost":{cost}}}}}}}"#
    );
    let value = to_value(assemble("responses", &raw).unwrap()).unwrap();
    assert!(value.get("_hidden_params").is_none());
    assert_eq!(value["usage"]["completion_tokens"], 0_i64);
}

#[test]
fn responses_cost_survives_usage_failure() {
    let value = assemble("create", r#"{"type":"response.failed","response":{"usage":{"input_tokens":[],"output_tokens":0,"cost":2}}}"#).unwrap();
    let response = to_value(value).unwrap();
    assert_eq!(response["usage"]["input_tokens"], json!([]));
    assert_eq!(
        response["_hidden_params"]["additional_headers"]["llm_provider-x-litellm-response-cost"],
        2_i64
    );
}

#[test]
fn interaction_nested_takes_precedence() {
    let result = assemble("create_interaction", r#"{"event_type":"interaction.completed","status":"completed","id":"outer","interaction":{"id":"inside","steps":[],"future":1}}"#).unwrap();
    assert_eq!(
        result,
        from_str::<Json>(
            r#"{
                "id":"inside","object":"interaction","model":null,"agent":null,
                "status":null,"created":null,"updated":null,"outputs":null,
                "steps":[],"usage":null,"future":1
            }"#
        )
        .unwrap()
    );
}

#[rstest]
#[case::legacy("create", "interaction.complete", r#"{"id":"discard"}"#)]
#[case::completed("acreate_interaction", "interaction.completed", "null")]
#[case::other("acreate", "step.stop", "null")]
fn interaction_status_trims_event_fields(
    #[case] call: &str,
    #[case] event: &str,
    #[case] nested: &str,
) {
    let source = format!(
        r#"{{"event_type":"{event}","id":"remain","status":"completed","delta":{{}},"index":4,"step":{{}},"interaction_id":"gone","interaction":{nested},"object":"legacy","agent":"a","created":"now","updated":"then","model":"m","outputs":[],"steps":[],"usage":{{"tokens":9}},"unknown":true}}"#
    );
    let response = assemble(call, &source).unwrap();
    assert_eq!(
        response,
        from_str::<Json>(
            r#"{
                "id":"remain","status":"completed","object":"legacy","agent":"a",
                "created":"now","updated":"then","model":"m","outputs":[],"steps":[],
                "usage":{"tokens":9},"unknown":true
            }"#
        )
        .unwrap()
    );
}

#[rstest]
#[case::absent(r#"{"event_type":"interaction.completed"}"#)]
#[case::progress(r#"{"status":"in_progress","interaction":{"id":"unused"}}"#)]
#[case::requires_action(r#"{"event_type":"interaction.requires_action","object":"interaction"}"#)]
fn interaction_unfinished_never_delegates(#[case] raw: &str) {
    assert_eq!(assemble("create_interaction", raw), None);
}

#[test]
fn delegates_chat_before_interaction() {
    let logging = state("create", Some(true));
    let chat = SuccessResult::Chat(
        from_str(r#"{"id":"chatcmpl-fixed","object":"chat.completion"}"#).unwrap(),
    );
    assert_eq!(
        ASSEMBLER
            .assemble(&logging, &chat, SuccessMode::Async)
            .as_ref(),
        Some(chat.response())
    );
}

#[test]
fn delegates_text_before_interaction() {
    let text = r#"{"event_type":"interaction.requires_action","object":"text_completion"}"#;
    assert_eq!(
        assemble("create_interaction", text),
        Some(from_str(text).unwrap())
    );
}

#[rstest]
#[case::disabled(Some(false))]
#[case::absent(None)]
fn stream_gate_all_shapes(#[case] flag: Option<bool>) {
    let mut logging = state("create", flag);
    let interaction = SuccessResult::Other(from_str(r#"{"status":"completed"}"#).unwrap());
    assert_eq!(
        ASSEMBLER.assemble(&logging, &interaction, SuccessMode::Sync),
        None
    );
    logging.call_type = "responses".to_owned();
    let terminal =
        SuccessResult::Other(from_str(r#"{"type":"response.incomplete","response":{}}"#).unwrap());
    assert_eq!(
        ASSEMBLER.assemble(&logging, &terminal, SuccessMode::Async),
        None
    );
    logging.call_type = "completion".to_owned();
    let chat = SuccessResult::Chat(from_str("{}").unwrap());
    assert_eq!(ASSEMBLER.assemble(&logging, &chat, SuccessMode::Sync), None);
}

#[test]
fn delegates_chat_and_text() {
    let chat = SuccessResult::Chat(from_str(r#"{"id":"served"}"#).unwrap());
    assert_eq!(
        ASSEMBLER
            .assemble(&state("completion", Some(true)), &chat, SuccessMode::Sync)
            .as_ref(),
        Some(chat.response())
    );
    let text = r#"{"object":"text_completion"}"#;
    assert_eq!(assemble("completion", text), Some(from_str(text).unwrap()));
    assert_eq!(assemble("completion", r#"{"status":"completed"}"#), None);
    assert_eq!(
        assemble("responses", r#"{"type":"response.created","response":{}}"#),
        None
    );
    assert_eq!(
        assemble(
            "responses",
            r#"{"type":"response.completed","response":false}"#
        ),
        None
    );
}

fn logged(logging: &mut LoggingState, raw: &str) -> Json {
    let result = SuccessResult::Other(from_str(raw).unwrap());
    let SuccessResult::Chat(chat) = ASSEMBLER.logged_result(logging, result).unwrap() else {
        panic!("expected a chat result")
    };
    chat
}

#[test]
fn logged_chat_and_streamed_id() {
    let mut logging = state(ANTHROPIC, Some(false));
    let chat = SuccessResult::Chat(from_str(r#"{"id":"original","extra":1}"#).unwrap());
    assert_eq!(
        ASSEMBLER.logged_result(&mut logging, chat.clone()).unwrap(),
        chat
    );
    logging.streamed_anthropic_message_id = Some("msg_stream".to_owned());
    assert_eq!(
        ASSEMBLER.logged_result(&mut logging, chat).unwrap(),
        SuccessResult::Chat(from_str(r#"{"id":"msg_stream","extra":1}"#).unwrap())
    );
}

#[rstest]
#[case::body(None, "msg_body")]
#[case::override_id(Some("msg_stream"), "msg_stream")]
fn logged_anthropic_dict(#[case] streamed: Option<&str>, #[case] expected: &str) {
    let mut logging = state(ANTHROPIC, Some(true));
    logging.streamed_anthropic_message_id = streamed.map(str::to_owned);
    logging
        .optional_params
        .insert("speed".to_owned(), Json::Text("fast".to_owned()));
    let details = logging.model_call_details.clone();
    let value = to_value(logged(&mut logging, BODY)).unwrap();
    assert_eq!(value["id"], expected);
    assert_eq!(value["model"], "claude");
    assert_eq!(value["choices"][0]["message"]["content"], "hello");
    assert_eq!(value["usage"]["speed"], "fast");
    assert_eq!(
        Json::deserialize(&value["_hidden_params"]["additional_headers"]).unwrap(),
        Json::Object(Extra::new())
    );
    assert_eq!(logging.model_call_details, details);
}

fn assert_post_call(logging: &LoggingState, body: &str) {
    let details = &logging.model_call_details;
    assert_eq!(details.get("input"), Some(&Json::List(Vec::new())));
    assert_eq!(
        details.get("original_response"),
        Some(&Json::Text(body.to_owned()))
    );
    assert_eq!(
        details.get("additional_args"),
        Some(&from_str::<Json>(r#"{"complete_input_dict":{}}"#).unwrap())
    );
    assert_eq!(
        details.get("log_event_type"),
        Some(&Json::Text("post_api_call".to_owned()))
    );
    assert!(!details.contains_key("httpx_response"));
}

#[test]
fn logged_anthropic_upstream() {
    let mut logging = state(ANTHROPIC, None);
    logging.httpx_response = Some(upstream(BODY));
    logging
        .model_call_details
        .insert("input".to_owned(), Json::Text("previous".to_owned()));
    logging.model_call_details.insert(
        "log_event_type".to_owned(),
        Json::Text("successful_api_call".to_owned()),
    );
    let value = to_value(logged(&mut logging, r#"{"id":"served"}"#)).unwrap();
    assert_eq!(value["id"], "served");
    assert_eq!(value["usage"]["total_tokens"], 5_i64);
    assert_eq!(
        value["_hidden_params"]["additional_headers"]["llm_provider-request-id"],
        "trace"
    );
    assert_post_call(&logging, BODY);
    assert!(logging.httpx_response.is_some());
}

#[test]
fn logged_anthropic_null_and_error() {
    let mut logging = state(ANTHROPIC, None);
    let value = to_value(logged(&mut logging, "null")).unwrap();
    assert_eq!(value["model"], "requested");
    assert!(value["id"].as_str().unwrap().starts_with("chatcmpl-"));
    assert!(value.get("usage").is_none());
    let invalid = SuccessResult::Other(from_str("{}").unwrap());
    ASSEMBLER.logged_result(&mut logging, invalid).unwrap_err();
}

#[rstest]
#[case::bare(None)]
#[case::terminal(Some("response.completed"))]
#[case::incomplete(Some("response.incomplete"))]
#[case::failed(Some("response.failed"))]
fn logged_responses_translation(#[case] event: Option<&str>) {
    let mut logging = state(ANTHROPIC, None);
    let served = "resp_bGl0ZWxsbTpjdXN0b21fbGxtX3Byb3ZpZGVyOm9wZW5haTttb2RlbF9pZDpncHQtNG87cmVzcG9uc2VfaWQ6cmVzcF9h";
    let response = format!(
        r#"{{"id":"{served}","object":"response","model":"upstream","created_at":1,
        "output":[{{"type":"message","id":"msg_1","status":"completed","role":"assistant",
        "content":[{{"type":"output_text","text":"hi","annotations":[]}}]}}],
        "_hidden_params":{{"extra":true}}}}"#
    );
    let raw = match event {
        Some(kind) => format!(r#"{{"type":"{kind}","response":{response}}}"#),
        None => response,
    };
    let value = to_value(logged(&mut logging, &raw)).unwrap();
    assert_eq!(value["id"], served);
    assert_eq!(value["model"], "requested");
    assert_eq!(value["choices"][0]["message"]["content"], "hi");
    assert_eq!(value["_hidden_params"]["extra"], json!(true));
}

#[rstest]
#[case::error(r#"{"input_tokens":2,"output_tokens":3,"total_tokens":5}"#, true)]
#[case::absent("null", false)]
#[case::chat_usage(r#"{"prompt_tokens":2}"#, false)]
fn logged_responses_fallback(#[case] usage: &str, #[case] has_usage: bool) {
    let mut logging = state(ANTHROPIC, None);
    let raw = format!(
        r#"{{"object":"response","id":"resp_fallback","created_at":1,"output":[],"model":"other","error":{{"message":"bad"}},"usage":{usage}}}"#
    );
    let value = to_value(logged(&mut logging, &raw)).unwrap();
    assert_eq!(value["id"], "resp_fallback");
    assert_eq!(value["model"], "requested");
    assert_eq!(value["choices"][0]["message"]["content"], json!(null));
    assert_eq!(value.get("usage").is_some(), has_usage);
    if has_usage {
        assert_eq!(value["usage"]["completion_tokens"], 3_i64);
    }
}

#[rstest]
#[case::generate("generate_content")]
#[case::async_generate("agenerate_content")]
fn logged_genai_body(#[case] call: &str) {
    let mut logging = state(call, Some(false));
    let missing = ASSEMBLER
        .logged_result(&mut logging, SuccessResult::Other(Json::Null))
        .unwrap_err();
    assert_eq!(
        missing.to_string(),
        "Google GenAI Generate Content: httpx_response is None"
    );
    logging.httpx_response = Some(upstream(r#"{"candidates":"private data"}"#));
    let invalid = ASSEMBLER
        .logged_result(&mut logging, SuccessResult::Other(Json::Null))
        .unwrap_err();
    assert!(!invalid.to_string().contains("private data"));
    logging.httpx_response = Some(upstream("broken"));
    ASSEMBLER
        .logged_result(&mut logging, SuccessResult::Other(Json::Null))
        .unwrap_err();
    logging.httpx_response = Some(upstream(GOOGLE));
    let value = to_value(logged(&mut logging, BODY)).unwrap();
    assert_eq!(value["id"], "genai");
    assert_eq!(value["model"], "requested");
    assert_eq!(value["choices"][0]["message"]["content"], "answer");
    assert_eq!(value["usage"]["total_tokens"], 5_i64);
    assert_eq!(
        value["_hidden_params"]["provider_specific_fields"]["traffic_type"],
        "ON_DEMAND"
    );
    assert_eq!(
        value["_hidden_params"]["vertex_ai_safety_results"],
        json!([])
    );
    assert!(value.get("service_tier").is_none());
}

#[rstest]
#[case::send("send_message")]
#[case::async_send("asend_message")]
fn logged_a2a_preserves_hidden(#[case] call: &str) {
    let mut logging = state(call, Some(false));
    let result = SuccessResult::Other(
        from_str(r#"{"usage":{"old":true},"_hidden_params":{"cost":1}}"#).unwrap(),
    );
    assert_eq!(
        ASSEMBLER
            .logged_result(&mut logging, result.clone())
            .unwrap(),
        result
    );
    logging
        .model_call_details
        .insert("usage".to_owned(), Json::Null);
    assert_eq!(
        ASSEMBLER
            .logged_result(&mut logging, result.clone())
            .unwrap(),
        result
    );
    logging
        .model_call_details
        .insert("usage".to_owned(), from_str("{}").unwrap());
    assert_eq!(
        ASSEMBLER.logged_result(&mut logging, result).unwrap(),
        SuccessResult::Other(from_str(r#"{"usage":{},"_hidden_params":{"cost":1}}"#).unwrap())
    );
}

#[rstest]
#[case::async_anthropic("aanthropic_messages")]
#[case::chat("completion")]
fn logged_other_types_pass_through(#[case] call: &str) {
    let mut logging = state(call, Some(true));
    logging.streamed_anthropic_message_id = Some("msg_1".to_owned());
    let result = SuccessResult::Other(from_str(BODY).unwrap());
    assert_eq!(
        ASSEMBLER
            .logged_result(&mut logging, result.clone())
            .unwrap(),
        result
    );
}

#[test]
fn logged_reasoning_estimate_and_call_slots() {
    let mut logging = state(ANTHROPIC, None);
    let thinking = BODY.replace(
        r#"{"type":"text","text":"hello"}"#,
        r#"{"type":"thinking","thinking":"hello world","signature":"sig"}"#,
    );
    let value = to_value(logged(&mut logging, &thinking)).unwrap();
    let message = &value["choices"][0]["message"];
    assert_eq!(message["reasoning_content"], "hello world");
    assert_eq!(message.get("tool_calls"), Some(&json!(null)));
    assert_eq!(message.get("function_call"), Some(&json!(null)));
    assert_eq!(
        Json::deserialize(&value["usage"]["completion_tokens_details"]).unwrap(),
        from_str::<Json>(r#"{"reasoning_tokens":2,"text_tokens":1}"#).unwrap()
    );
}

#[test]
fn logged_genai_details_and_choices() {
    let mut logging = state("generate_content", Some(true));
    logging.httpx_response = Some(upstream(GOOGLE));
    let value = to_value(logged(&mut logging, "null")).unwrap();
    let choice = &value["choices"][0];
    assert!(choice.get("logprobs").is_none());
    assert_eq!(
        choice["provider_specific_fields"]["native_finish_reason"],
        "STOP"
    );
    assert_eq!(choice["message"].get("tool_calls"), Some(&json!(null)));
    assert!(choice["message"].get("audio").is_none());
    assert_eq!(
        Json::deserialize(&value["usage"]["completion_tokens_details"]).unwrap(),
        from_str::<Json>(r#"{"text_tokens":3}"#).unwrap()
    );
    assert_eq!(
        Json::deserialize(&value["usage"]["prompt_tokens_details"]).unwrap(),
        from_str::<Json>(
            r#"{
                "audio_tokens":null,"cached_tokens":null,"image_tokens":null,
                "text_tokens":null,"video_tokens":null
            }"#
        )
        .unwrap()
    );
}

#[test]
fn logged_genai_cached_prompt() {
    let mut logging = state("generate_content", None);
    logging.httpx_response = Some(upstream(
        r#"{"usageMetadata":{"promptTokenCount":4,"cachedContentTokenCount":2,"totalTokenCount":4}}"#,
    ));
    let value = to_value(logged(&mut logging, "null")).unwrap();
    assert_eq!(value["usage"]["cache_read_input_tokens"], 2_i64);
    assert_eq!(
        value["usage"]["prompt_tokens_details"]["cached_tokens"],
        2_i64
    );
}

#[test]
fn logged_genai_blocked_prompt() {
    let mut logging = state("generate_content", None);
    logging.httpx_response = Some(upstream(
        r#"{"promptFeedback":{"blockReason":"SAFETY"},"usageMetadata":{"promptTokenCount":4,"totalTokenCount":4}}"#,
    ));
    let value = to_value(logged(&mut logging, "null")).unwrap();
    assert_eq!(
        Json::deserialize(&value["usage"]).unwrap(),
        from_str::<Json>(
            r#"{
                "prompt_tokens":4, "completion_tokens":0, "total_tokens":4,
                "prompt_tokens_details":null, "completion_tokens_details":null
            }"#
        )
        .unwrap()
    );
}

#[test]
fn logged_httpx_failure_records_post_call_before_decode() {
    let mut logging = state(ANTHROPIC, Some(false));
    logging.httpx_response = Some(upstream("private invalid body"));
    logging
        .optional_params
        .insert("speed".to_owned(), Json::Text("fast".to_owned()));
    let optional = logging.optional_params.clone();
    let error = ASSEMBLER
        .logged_result(&mut logging, SuccessResult::Other(Json::Null))
        .unwrap_err();
    assert!(!error.to_string().contains("private"));
    assert_post_call(&logging, "private invalid body");
    assert_eq!(logging.optional_params, optional);
    assert_eq!(
        logging.httpx_response.unwrap().body.as_slice(),
        b"private invalid body"
    );
}

#[test]
fn logged_dict_requires_a_valid_message() {
    let mut logging = state(ANTHROPIC, None);
    let invalid = BODY.replace("assistant", "user");
    ASSEMBLER
        .logged_result(
            &mut logging,
            SuccessResult::Other(from_str(&invalid).unwrap()),
        )
        .unwrap_err();
}

#[test]
fn logged_empty_output_fallback_keeps_streamed_id() {
    let mut logging = state(ANTHROPIC, Some(true));
    logging.streamed_anthropic_message_id = Some("msg_live".to_owned());
    let response = logged(
        &mut logging,
        r#"{"id":"resp_1","object":"response","created_at":2,"output":[]}"#,
    );
    let value = to_value(response).unwrap();
    assert_eq!(value["id"], "msg_live");
    assert_eq!(value["model"], "requested");
    assert_eq!(
        Json::deserialize(&value["choices"][0]["message"]).unwrap(),
        from_str::<Json>(
            r#"{"role":"assistant","content":null,"function_call":null,"tool_calls":null}"#
        )
        .unwrap()
    );
    assert!(value.get("usage").is_none());
}
