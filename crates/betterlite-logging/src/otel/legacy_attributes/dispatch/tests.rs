#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use opentelemetry::Value;
use opentelemetry::trace::{Span as _, Tracer as _, TracerProvider as _};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use rstest::rstest;

use super::{redact_messages, set_attributes, set_event_attributes};
use crate::otel::legacy_attributes::context::AttributeContext;
use crate::otel::legacy_attributes::error::LegacyAttributesError;
use crate::otel::legacy_policy::capture::CaptureMode;
use crate::otel::legacy_policy::config::OpenTelemetryConfig;
use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;

const GENERIC_ONLY_KEYS: [&str; 4] = [
    "hidden_params",
    "litellm.call_id",
    "metadata.trace_name",
    "gen_ai.request.id",
];

fn map(text: &str) -> MetadataMap {
    serde_json::from_str(text).expect("map")
}

fn value(text: &str) -> OtelModelValue {
    serde_json::from_str(text).expect("value")
}

fn context<'request>(
    config: &'request OpenTelemetryConfig,
    callback_name: Option<&'request str>,
) -> AttributeContext<'request> {
    AttributeContext {
        callback_name,
        config,
        capture_mode: CaptureMode::SpanAndEvent,
    }
}

fn export(
    context: &AttributeContext<'_>,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
) -> (SpanData, Result<(), LegacyAttributesError>) {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let mut span = provider.tracer("b3856-dispatch").start("case");
    let result = set_attributes(&mut span, context, kwargs, response);
    span.end();
    let spans = exporter.get_finished_spans().expect("spans");
    (spans.into_iter().next().expect("one span"), result)
}

fn run(
    context: &AttributeContext<'_>,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
) -> (BTreeMap<String, Value>, Result<(), LegacyAttributesError>) {
    let (data, result) = export(context, kwargs, response);
    (span_attributes(&data), result)
}

fn span_attributes(data: &SpanData) -> BTreeMap<String, Value> {
    data.attributes
        .iter()
        .map(|pair| (pair.key.to_string(), pair.value.clone()))
        .collect()
}

fn event_names(context: &AttributeContext<'_>, kwargs: &MetadataMap) -> Vec<String> {
    let (data, result) = export(context, kwargs, None);
    result.expect("langtrace attributes");
    data.events
        .iter()
        .map(|event| event.name.to_string())
        .collect()
}

fn chat_kwargs() -> MetadataMap {
    map(r#"{
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hello"}],
            "optional_params": {"stream": true, "max_tokens": 50},
            "litellm_params": {"custom_llm_provider": "openai"},
            "standard_logging_object": {
                "id": "chatcmpl-1",
                "call_type": "acompletion",
                "litellm_call_id": "call-1",
                "request_id": "request-1",
                "metadata": {"trace_name": "demo"},
                "hidden_params": {"litellm_model_name": "gpt-4o"}
            }
        }"#)
}

fn chat_response() -> OtelModelValue {
    value(
        r#"{"id": "chatcmpl-1", "model": "gpt-4o",
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {"total_tokens": 3, "completion_tokens": 1, "prompt_tokens": 2}}"#,
    )
}

fn assert_no_generic_keys(attributes: &BTreeMap<String, Value>) {
    for key in GENERIC_ONLY_KEYS {
        assert!(
            !attributes.contains_key(key),
            "{key} came from the generic flow"
        );
    }
}

#[test]
fn langtrace_hands_the_span_to_the_langtrace_writer() {
    let config = OpenTelemetryConfig::default();
    let response = chat_response();
    let (attributes, result) = run(
        &context(&config, Some("langtrace")),
        &chat_kwargs(),
        Some(&response),
    );
    result.expect("attributes");
    assert_eq!(
        attributes.get("langtrace.service.name"),
        Some(&Value::from("openai"))
    );
    assert_eq!(
        attributes.get("gen_ai.operation.name"),
        Some(&Value::from("chat"))
    );
    assert_no_generic_keys(&attributes);
}

#[test]
fn langtrace_without_a_response_writes_the_request_and_no_completion_event() {
    let config = OpenTelemetryConfig::default();
    let context = context(&config, Some("langtrace"));
    assert_eq!(
        event_names(&context, &chat_kwargs()),
        vec!["gen_ai.content.prompt".to_owned()]
    );
    let (attributes, result) = run(&context, &chat_kwargs(), None);
    result.expect("attributes");
    assert_eq!(
        attributes.get("langtrace.service.name"),
        Some(&Value::from("openai"))
    );
    assert_eq!(
        attributes.get("gen_ai.request.max_tokens"),
        Some(&Value::from(50_i64))
    );
}

#[test]
fn langfuse_otel_hands_the_span_to_the_langfuse_writer() {
    let config = OpenTelemetryConfig::default();
    let response = chat_response();
    let (attributes, result) = run(
        &context(&config, Some("langfuse_otel")),
        &chat_kwargs(),
        Some(&response),
    );
    result.expect("attributes");
    assert_eq!(
        attributes.get("langfuse.observation.type"),
        Some(&Value::from("generation"))
    );
    assert_eq!(
        attributes.get("llm.is_streaming"),
        Some(&Value::from("True"))
    );
    assert_no_generic_keys(&attributes);
}

#[test]
fn weave_otel_hands_the_span_to_the_weave_writer() {
    let config = OpenTelemetryConfig::default();
    let response = chat_response();
    let (attributes, result) = run(
        &context(&config, Some("weave_otel")),
        &chat_kwargs(),
        Some(&response),
    );
    result.expect("attributes");
    assert_eq!(
        attributes.get("openinference.span.kind"),
        Some(&Value::from("LLM"))
    );
    assert_no_generic_keys(&attributes);
}

#[rstest]
#[case::langtrace("langtrace")]
#[case::langfuse_otel("langfuse_otel")]
#[case::weave_otel("weave_otel")]
fn a_vendor_callback_exports_each_attribute_key_once(#[case] callback_name: &str) {
    let config = OpenTelemetryConfig::default();
    let (data, result) = export(
        &context(&config, Some(callback_name)),
        &chat_kwargs(),
        Some(&chat_response()),
    );
    result.expect("attributes");
    let mut names: Vec<&str> = data
        .attributes
        .iter()
        .map(|pair| pair.key.as_str())
        .collect();
    let written = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), written);
}

#[test]
fn a_repeated_vendor_key_keeps_the_last_value() {
    let config = OpenTelemetryConfig::default();
    let (data, result) = export(
        &context(&config, Some("langfuse_otel")),
        &chat_kwargs(),
        Some(&chat_response()),
    );
    result.expect("attributes");
    let input = data
        .attributes
        .iter()
        .find(|pair| pair.key.as_str() == "langfuse.observation.input")
        .map(|pair| pair.value.to_string())
        .expect("observation input");
    let parsed: OtelModelValue = serde_json::from_str(&input).expect("json text");
    assert!(parsed.as_array().is_some());
}

#[rstest]
#[case::base_otel_name(Some("otel"))]
#[case::no_name(None)]
fn other_callback_names_run_the_generic_flow(#[case] callback_name: Option<&str>) {
    let config = OpenTelemetryConfig::default();
    let response = chat_response();
    let (attributes, result) = run(
        &context(&config, callback_name),
        &chat_kwargs(),
        Some(&response),
    );
    result.expect("attributes");
    assert_eq!(
        attributes.get("metadata.trace_name"),
        Some(&Value::from("demo"))
    );
    assert_eq!(
        attributes.get("litellm.call_id"),
        Some(&Value::from("call-1"))
    );
}

#[test]
fn missing_standard_logging_object_returns_the_error_without_attributes() {
    let config = OpenTelemetryConfig::default();
    let kwargs = map(r#"{"model": "gpt-4o", "optional_params": {"stream": true}}"#);
    let response = chat_response();
    let (attributes, result) = run(&context(&config, None), &kwargs, Some(&response));
    assert!(matches!(
        result,
        Err(LegacyAttributesError::MissingStandardLoggingObject)
    ));
    assert!(attributes.is_empty());
}

#[rstest]
#[case::global_only("{}", "{}", (false, true))]
#[case::explicit_off(r#"{"turn_off_message_logging":false}"#, "{}", (false, false))]
#[case::request_only(r#"{"turn_off_message_logging":true}"#, "{}", (true, true))]
#[case::header("{}", r#"{"x-litellm-enable-message-redaction":true}"#, (true, true))]
#[case::disable("{}", r#"{"litellm-disable-message-redaction":true}"#, (false, false))]
fn request_precedence(
    #[case] dynamic: &str,
    #[case] headers: &str,
    #[case] expected: (bool, bool),
) {
    let kwargs = map(&format!(
        r#"{{"litellm_params":{{"metadata":{{"headers":{headers}}}}},"standard_callback_dynamic_params":{dynamic}}}"#,
    ));
    assert_eq!(redact_messages(&kwargs, false), expected.0);
    assert_eq!(redact_messages(&kwargs, true), expected.1);
}

#[test]
fn langtrace_masks_prompts_from_both_message_sources() {
    let config = OpenTelemetryConfig::default();
    let kwargs = map(r#"{
        "messages":[{"role":"user","content":"first secret"}],
        "optional_params":{"messages":[{"role":"user","content":"second secret"}]},
        "standard_callback_dynamic_params":{"turn_off_message_logging":true}
    }"#);
    let context = context(&config, Some("langtrace"));
    let (span, result) = export(&context, &kwargs, None);
    result.unwrap();
    assert_eq!(span.events.len(), 1);
    let attributes = format!("{:?}", span.events[0].attributes);
    assert!(attributes.contains("redacted-by-litellm"));
    assert!(!attributes.contains("first secret"));
    assert!(!attributes.contains("second secret"));
}

#[rstest]
#[case::arize("arize")]
#[case::phoenix("arize_phoenix")]
#[case::weave("weave_otel")]
fn private_chat_keeps_choice_metadata(#[case] vendor: &str) {
    let config = OpenTelemetryConfig::default();
    let mut kwargs = chat_kwargs();
    kwargs.insert(
        "standard_callback_dynamic_params".to_owned(),
        value(r#"{"turn_off_message_logging":true}"#),
    );
    let response = value(
        r#"{"id":"chatcmpl-1","choices":[{"index":0,"finish_reason":"length",
        "message":{"role":"assistant","content":"private reply","reasoning_content":"private reasoning"}}]}"#,
    );
    let (attributes, result) = run(&context(&config, Some(vendor)), &kwargs, Some(&response));
    result.unwrap();
    let all = format!("{attributes:?}");
    assert!(!all.contains("hello"));
    assert!(!all.contains("private reply"));
    assert!(!all.contains("private reasoning"));
    let input = attributes["input.value"].to_string();
    assert!(input.contains("redacted-by-litellm"));
    assert!(!all.contains("assistant"));
    if vendor == "weave_otel" {
        assert_json(
            &attributes["output.value"].to_string(),
            r#"{"id":"chatcmpl-1","choices":[{"index":0,"finish_reason":"length"}]}"#,
        );
    } else {
        assert_eq!(
            attributes.get("llm.input_messages.0.message.content"),
            Some(&Value::from("redacted-by-litellm"))
        );
    }
}

#[test]
fn private_choice_logprobs() {
    let response = value(
        r#"{"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant"},
        "logprobs":{"content":[{"token":"private token","bytes":[112,114],"logprob":-1}]}}]}"#,
    );
    let output = private_weave_output("acompletion", &response);
    assert!(!output.contains("[112,114]"));
    assert!(output.contains(r#""finish_reason":"stop""#));
}

#[test]
fn private_weave_masks_side_fields() {
    let response = value(
        r#"{"choices":[{"index":0,"message":{"role":"assistant",
            "reasoning_items":[{"type":"reasoning","summary":[{"text":"private reasoning"}]}]}},
        {"index":1,"delta":{"role":"assistant","images":[{"image_url":{"url":"private image"}}],
            "refusal":"private refusal",
            "reasoning_items":[{"type":"reasoning","summary":[{"text":"private delta"}]}]}}]}"#,
    );
    let output = private_weave_output("acompletion", &response);
    assert!(output.contains(r#""index":0"#));
    assert!(output.contains(r#""index":1"#));
}

#[rstest]
#[case::message("message")]
#[case::delta("delta")]
fn private_custom_input(#[case] field: &str) {
    let response = value(&format!(
        r#"{{"choices":[{{"index":0,"finish_reason":"tool_calls","{field}":{{"role":"assistant",
            "tool_calls":[{{"id":"call-1","type":"custom",
            "custom":{{"name":"lookup","input":"private input"}}}}]}}}}]}}"#
    ));
    let output = private_weave_output("acompletion", &response);
    assert!(output.contains(r#""finish_reason":"tool_calls""#));
    assert!(!output.contains("lookup"));
    assert!(!output.contains("call-1"));
}

#[test]
fn private_weave_clears_reasoning() {
    let config = OpenTelemetryConfig::default();
    let context = context(&config, Some("weave_otel"));
    let mut kwargs = map(r#"{"standard_logging_object":{"call_type":"aresponses"}}"#);
    let response = value(
        r#"{"id":"resp-1","reasoning":{"summary":"private reasoning"},"instructions":"private instructions",
        "output":[{"type":"reasoning","summary":[{"text":"private summary"}]},
                  {"type":"message","content":[{"type":"output_text","text":"private text",
                    "logprobs":[{"token":"private token","bytes":[42],"logprob":-1}]}]}]}"#,
    );
    let (visible, result) = run(&context, &kwargs, Some(&response));
    result.unwrap();
    let original = visible["output.value"].to_string();
    assert!(original.contains("private reasoning"));
    assert!(original.contains("private summary"));
    assert!(original.contains("private text"));
    assert!(original.contains("private instructions"));
    assert!(original.contains("private token"));

    kwargs.insert(
        "standard_callback_dynamic_params".to_owned(),
        value(r#"{"turn_off_message_logging":true}"#),
    );
    let (hidden, result_hidden) = run(&context, &kwargs, Some(&response));
    result_hidden.unwrap();
    let output = hidden["output.value"].to_string();
    assert!(!output.contains("private"));
    assert_json(
        &output,
        r#"{"id":"resp-1","output":[{"type":"reasoning"},{"type":"message"}]}"#,
    );
}

#[rstest]
#[case::arize("arize", "embedding")]
#[case::weave("weave_otel", "aembedding")]
#[case::vector_without_call_type("weave_otel", "")]
fn private_embedding_keeps_usage(#[case] vendor: &str, #[case] call_type: &str) {
    let config = OpenTelemetryConfig::default();
    let context = context(&config, Some(vendor));
    let mut kwargs = map(&format!(
        r#"{{"standard_logging_object":{{"call_type":"{call_type}"}}}}"#
    ));
    let response = value(
        r#"{"object":"list","model":"embed-v3","usage":{"total_tokens":7,"prompt_tokens":7},
            "data":[{"index":0,"object":"embedding","embedding":"private-vector"}]}"#,
    );
    let (visible, result) = run(&context, &kwargs, Some(&response));
    result.unwrap();
    assert_eq!(
        visible.get("embedding.vector.0"),
        Some(&Value::from("private-vector"))
    );

    kwargs.insert(
        "standard_callback_dynamic_params".to_owned(),
        value(r#"{"turn_off_message_logging":true}"#),
    );
    let (hidden, result_hidden) = run(&context, &kwargs, Some(&response));
    result_hidden.unwrap();
    assert!(!format!("{hidden:?}").contains("private-vector"));
    assert!(!hidden.contains_key("embedding.vector.0"));
    assert_eq!(
        hidden.get("llm.response.model"),
        Some(&Value::from("embed-v3"))
    );
    assert_eq!(hidden.get("llm.token_count.prompt"), Some(&Value::I64(7)));
    assert_eq!(hidden.get("llm.token_count.total"), Some(&Value::I64(7)));
    if vendor == "weave_otel" {
        let output = hidden["output.value"].to_string();
        assert!(!output.contains(r#""data":"#));
        assert!(output.contains(r#""object":"list""#));
    }
}

#[rstest]
#[case::sync(r#"{"call_type":"embedding","standard_logging_object":{}}"#)]
#[case::async_call(r#"{"standard_logging_object":{"call_type":"aembedding"}}"#)]
#[case::images(r#"{"standard_logging_object":{"call_type":"image_generation"}}"#)]
fn private_reply_omits_empty_data(#[case] fields: &str) {
    let config = OpenTelemetryConfig::default();
    let mut kwargs = map(fields);
    kwargs.insert(
        "standard_callback_dynamic_params".to_owned(),
        value(r#"{"turn_off_message_logging":true}"#),
    );
    let response = value(r#"{"data":[],"model":"response-model","usage":{"total_tokens":1}}"#);
    let (attributes, result) = run(
        &context(&config, Some("weave_otel")),
        &kwargs,
        Some(&response),
    );
    result.unwrap();
    let output = attributes["output.value"].to_string();
    assert_json(
        &output,
        r#"{"model":"response-model","usage":{"total_tokens":1}}"#,
    );
}

#[test]
fn request_redaction_overrides_span_capture() {
    let mut kwargs = chat_kwargs();
    kwargs.insert(
        "standard_callback_dynamic_params".to_owned(),
        value(r#"{"turn_off_message_logging":true}"#),
    );
    let config = OpenTelemetryConfig::default();
    let (attributes, result) = run(&context(&config, None), &kwargs, Some(&chat_response()));
    result.unwrap();
    assert!(attributes.contains_key("litellm.call_id"));
    assert!(!attributes.contains_key("gen_ai.input.messages"));
    assert!(!attributes.contains_key("gen_ai.output.messages"));
}

fn vendor_attributes(
    vendor: &str,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
    global: bool,
) -> BTreeMap<String, Value> {
    let config = OpenTelemetryConfig::default();
    let context = context(&config, Some(vendor));
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let mut span = provider.tracer("privacy").start("vendor");
    set_event_attributes(&mut span, &context, kwargs, response, global).unwrap();
    span.end();
    let spans = exporter.get_finished_spans().unwrap();
    span_attributes(spans.first().unwrap())
}

#[rstest]
#[case::off(false)]
#[case::on(true)]
fn global_turn_off_redacts(#[case] global: bool) {
    let kwargs = map(r#"{
        "litellm_params":{"custom_llm_provider":"anthropic"},
        "additional_args":{"complete_input_dict":{"messages":[{"role":"user","content":"private input"}]}},
        "standard_logging_object":{"call_type":"anthropic_passthrough"}
    }"#);
    let response = value(r#"{"content":[{"type":"text","text":"private output"}]}"#);
    let exported = vendor_attributes("arize", &kwargs, Some(&response), global);
    let attributes = format!("{exported:?}");
    assert!(attributes.contains("openinference.span.kind"));
    assert_eq!(attributes.contains("private input"), !global);
    assert_eq!(attributes.contains("private output"), !global);
}

fn redacted_attributes(
    vendor: &str,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
    key: &str,
) -> BTreeMap<String, Value> {
    let visible = vendor_attributes(vendor, kwargs, response, false);
    let original = visible[key].to_string();
    assert!(original.contains("private"));
    let hidden = vendor_attributes(vendor, kwargs, response, true);
    assert!(
        hidden
            .values()
            .all(|value| !value.to_string().contains("private"))
    );
    hidden
}

fn assert_json(actual: &str, expected: &str) {
    assert_eq!(
        serde_json::from_str::<Json>(actual).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
}

#[rstest]
#[case::model_parameters(
    "llm.invocation_parameters",
    r#"{
        "optional_params":{"user":"private user","functions":[{"description":"private function"}],
            "tools":[{"function":{"name":"private tool","description":"private description"}}]},
        "standard_logging_object":{"call_type":"rerank","model_parameters":{
            "instructions":"private prompt","prediction":{"content":"private prediction"},
            "query":"private query","documents":["private document"],"stop":["private stop"],
            "tool_choice":{"function":{"name":"private choice"}},"reasoning_effort":["private effort"],
            "response_format":{"type":"json_schema","json_schema":{"description":"private schema"}},
            "unknown":"private string","unknown_list":[42],"unknown_object":{"value":true},
            "max_output_tokens":32,"stream":false,"seed":null}}}"#,
    r#"{"max_output_tokens":32,"stream":false,"seed":null,"response_format":{"type":"json_schema"}}"#
)]
#[case::metadata(
    "metadata",
    r#"{"metadata":{"display_name":"private display"},
        "standard_logging_object":{"call_type":"call_mcp_tool","metadata":{
            "trace_name":"private trace","mcp_tool_call_metadata":{
                "arguments":{"query":"private input"},"result":"private result"},
            "prompt_management_metadata":{"prompt_variables":{"topic":"private topic"}},
            "vector_store_request_metadata":[{"query":"private query","results":["private match"]}],
            "llm":{"tools":[{"name":"private tool"}]},"unknown":"private metadata","extra":42,
            "session_id":{"content":"private nested"},"user_api_key_team_id":"team-1","cache_hit":true}}}"#,
    r#"{"user_api_key_team_id":"team-1","cache_hit":true}"#
)]
fn private_request_fields(
    #[case] key: &str,
    #[case] request: &str,
    #[case] expected: &str,
    #[values("arize", "arize_phoenix", "weave_otel")] vendor: &str,
) {
    let hidden = redacted_attributes(vendor, &map(request), None, key);
    assert_json(&hidden[key].to_string(), expected);
    assert!(!hidden.contains_key("tool.name"));
}

#[rstest]
#[case::optional(r#"{"user":"private caller"}"#, "{}", None)]
#[case::model("{}", r#"{"user":"private caller"}"#, None)]
#[case::empty(r#"{"user":""}"#, r#"{"user":null}"#, Some("key-owner"))]
#[case::absent("{}", "{}", Some("key-owner"))]
fn private_user_precedence(
    #[case] optional: &str,
    #[case] model: &str,
    #[case] expected: Option<&'static str>,
    #[values("arize", "arize_phoenix", "weave_otel")] vendor: &str,
) {
    let metadata = r#"{"user_api_key_user_id":"key-owner","user_api_key_end_user_id":"session-1"}"#;
    let kwargs = map(&format!(
        r#"{{"optional_params":{optional},"standard_logging_object":{{
            "model_parameters":{model},"metadata":{metadata}}}}}"#
    ));
    let hidden = vendor_attributes(vendor, &kwargs, None, true);
    assert_eq!(hidden.get("user.id"), expected.map(Value::from).as_ref());
    assert!(!hidden.contains_key("llm.user"));
    assert!(!format!("{hidden:?}").contains("private caller"));
    assert_eq!(hidden["session.id"], Value::from("session-1"));
    assert_json(&hidden["metadata"].to_string(), metadata);
}

#[rstest]
#[case::name("call_mcp_tool", r#""name":"get_weather","#, Some("get_weather"))]
#[case::empty("call_mcp_tool", r#""name":"","#, Some("server.get_weather"))]
#[case::absent("call_mcp_tool", "", Some("server.get_weather"))]
#[case::other("acompletion", r#""name":"get_weather","#, None)]
fn private_mcp_tool_name(
    #[case] call_type: &str,
    #[case] name: &str,
    #[case] expected: Option<&'static str>,
    #[values("arize", "arize_phoenix", "weave_otel")] vendor: &str,
) {
    let kwargs = map(&format!(
        r#"{{"standard_logging_object":{{"call_type":"{call_type}","metadata":{{
            "mcp_tool_call_metadata":{{{name}"namespaced_tool_name":"server.get_weather",
                "arguments":{{"city":"private city"}},"result":"private forecast"}}}}}}}}"#
    ));
    let response = value(r#"{"content":[{"type":"text","text":"private result"}]}"#);
    let hidden = redacted_attributes(vendor, &kwargs, Some(&response), "metadata");
    assert_eq!(hidden.get("tool.name"), expected.map(Value::from).as_ref());
    assert_json(&hidden["metadata"].to_string(), "{}");
}

#[test]
fn private_langfuse_shared_attributes() {
    let kwargs = map(r#"{"standard_logging_object":{"call_type":"call_mcp_tool",
            "model_parameters":{"instructions":"private prompt","temperature":0.5},
            "metadata":{"mcp_tool_call_metadata":{"name":"lookup","arguments":{"q":"private input"}}}}}"#);
    let hidden = redacted_attributes("langfuse_otel", &kwargs, None, "metadata");
    assert_json(
        &hidden["llm.invocation_parameters"].to_string(),
        r#"{"temperature":0.5}"#,
    );
    assert_json(
        &hidden["metadata"].to_string(),
        r#"{"mcp_tool_call_metadata":{"name":"lookup"}}"#,
    );
    assert_eq!(hidden["tool.name"], Value::from("lookup"));
}

#[rstest]
#[case::arize("arize")]
#[case::phoenix("arize_phoenix")]
#[case::weave("weave_otel")]
fn private_response_output(#[case] vendor: &str) {
    let kwargs = map(r#"{"standard_logging_object":{"call_type":"aresponses"}}"#);
    let response = value(
        r#"{"id":"resp-1","unknown":"private top","provider_specific_fields":{
        "reasoningContentBlocks":[{"text":"private reasoning"}],"citationsContent":["private citation"]},
        "usage":{"total_tokens":4,"provider_specific_fields":{"text":"private usage"},
            "input_tokens_details":{"cached_tokens":2,"extra":"private detail"}},
        "output":[{"type":"message","content":[{"type":"output_text","text":"private reply"}]},
            {"type":"mcp_call","id":"mcp-1","status":"completed",
            "arguments":"private arguments","output":"private result"},
            {"type":"web_search_call","action":{"query":"private query"}},
            {"type":"file_search_call","queries":["private search"],"results":[{"text":"private match"}]},
            {"type":"function_call","arguments":"private input"},
            {"type":"unknown","content":"private extra","id":{"text":"private nested"}}]}"#,
    );
    let hidden = redacted_attributes(vendor, &kwargs, Some(&response), "output.value");
    assert_eq!(
        hidden["llm.token_count.prompt_details.cache_read"],
        Value::I64(2)
    );
    if vendor == "weave_otel" {
        assert_json(
            &hidden["output.value"].to_string(),
            r#"{"id":"resp-1","usage":{"total_tokens":4,"input_tokens_details":{"cached_tokens":2}},
        "output":[{"type":"message"},{"type":"mcp_call","id":"mcp-1","status":"completed"},{"type":"web_search_call"},
        {"type":"file_search_call"},{"type":"function_call"},{"type":"unknown"}]}"#,
        );
    } else {
        assert!(!hidden.contains_key("output.value"));
    }
}

#[rstest]
#[case::arize("arize")]
#[case::phoenix("arize_phoenix")]
#[case::weave("weave_otel")]
fn private_safe_fields(#[case] vendor: &str) {
    let kwargs = map(
        r#"{"standard_callback_dynamic_params":{"turn_off_message_logging":true},
        "standard_logging_object":{"model_parameters":{"tool_choice":"auto",
            "reasoning_effort":"low","service_tier":"default","instructions":"private prompt"},
            "metadata":{"user_api_key_hash":"hash","model_group":"group","deployment":"west",
                "api_base":"https://example.org","total_tokens":4,"response_time":2,"status":"success"}}}"#,
    );
    let response = value(
        r#"{"id":"resp-1","model":"model-1","object":"chat.completion",
        "created":123,"system_fingerprint":"fp-1","usage":{"total_tokens":4,
        "server_tool_use":{"web_search_requests":1},"completion_tokens_details":null}}"#,
    );
    let attributes = vendor_attributes(vendor, &kwargs, Some(&response), false);
    assert_json(
        &attributes["llm.invocation_parameters"].to_string(),
        r#"{"tool_choice":"auto","reasoning_effort":"low","service_tier":"default"}"#,
    );
    assert_json(
        &attributes["metadata"].to_string(),
        r#"{"user_api_key_hash":"hash","model_group":"group","deployment":"west",
            "api_base":"https://example.org","total_tokens":4,"response_time":2,"status":"success"}"#,
    );
    assert_eq!(attributes["llm.response.model"], Value::from("model-1"));
    assert_eq!(attributes["llm.token_count.total"], Value::I64(4));
    if vendor == "weave_otel" {
        assert_json(
            &attributes["output.value"].to_string(),
            &serde_json::to_string(&response).unwrap(),
        );
    }
}

fn private_weave_output(call_type: &str, response: &OtelModelValue) -> String {
    let kwargs = map(&format!(
        r#"{{"standard_logging_object":{{"call_type":"{call_type}"}}}}"#
    ));
    let hidden = redacted_attributes("weave_otel", &kwargs, Some(response), "output.value");
    hidden["output.value"].to_string()
}

#[rstest]
#[case::duration(
    "transcription",
    r#"{"usage":{"seconds":2.5,"text":"private audio"}}"#,
    r#"{"usage":{"seconds":2.5}}"#
)]
#[case::null_breakdown(
    "aresponses",
    r#"{"usage":{"input_tokens_details":{"cached_tokens_details":null,"context":"private input"}}}"#,
    r#"{"usage":{"input_tokens_details":{"cached_tokens_details":null}}}"#
)]
#[case::realtime(
    "realtime",
    r#"{"usage":{"input_token_details":{"cached_tokens":1,
        "cached_tokens_details":{"audio_tokens":1,"extra":"private audio"}},
        "output_token_details":{"text_tokens":8,"extra":"private text"}}}"#,
    r#"{"usage":{"input_token_details":{"cached_tokens":1,"cached_tokens_details":{"audio_tokens":1}},
        "output_token_details":{"text_tokens":8}}}"#
)]
#[case::completion(
    "acompletion",
    r#"{"usage":{"cost":1.5,"provider_specific_fields":{"text":"private content"},
            "prompt_tokens_details":{"tool_use_tokens":4,"character_count":120,"image_count":2,
                "video_length_seconds":2.5,"audio_length_seconds":0,"query_count":1,
                "google_maps_grounding_requests":3,"provider":"private note",
                "cache_creation_token_details":{"ephemeral_5m_input_tokens":5,
                    "ephemeral_1h_input_tokens":6,"unknown":7,"text":"private prompt"},
                "cached_tokens_details":{"text_tokens":8,"audio_tokens":null,"image_tokens":9,
                    "provider_specific_fields":{"text":"private cache"}}},
            "input_tokens_details":{"cached_tokens_details":{"text_tokens":2,"image_tokens":"private data"}},
            "completion_tokens_details":{"reasoning_tokens":11,"audio_tokens":{"text":"private audio"}}}}"#,
    r#"{"usage":{"cost":1.5,
            "prompt_tokens_details":{"tool_use_tokens":4,"character_count":120,"image_count":2,
                "video_length_seconds":2.5,"audio_length_seconds":0,"query_count":1,
                "google_maps_grounding_requests":3,
                "cache_creation_token_details":{"ephemeral_5m_input_tokens":5,"ephemeral_1h_input_tokens":6},
                "cached_tokens_details":{"text_tokens":8,"audio_tokens":null,"image_tokens":9}},
            "input_tokens_details":{"cached_tokens_details":{"text_tokens":2}},
            "completion_tokens_details":{"reasoning_tokens":11}}}"#
)]
fn private_weave_billing_counters(
    #[case] call_type: &str,
    #[case] response: &str,
    #[case] expected: &str,
) {
    let output = private_weave_output(call_type, &value(response));
    assert_json(&output, expected);
}

#[rstest]
#[case::message("message")]
#[case::delta("delta")]
fn private_provider_fields(#[case] field: &str) {
    let response = value(&format!(
        r#"{{"choices":[{{"{field}":{{"role":"assistant","provider_specific_fields":{{
            "refusal":"private refusal","reasoning_content":"private reasoning",
            "thinking_blocks":[{{"type":"thinking","thinking":"private thought"}}],
            "reasoningContentBlocks":["private block"],"citationsContent":["private citation"],
            "request_id":"req-1"}}}}}}]}}"#
    ));
    let output = private_weave_output("acompletion", &response);
    assert_json(&output, r#"{"choices":[{}]}"#);
}

#[rstest]
#[case::image(r#"{"type":"image_generation_call","id":"img-1","status":"completed","result":"private image"}"#, "img-1")]
#[case::interpreter(
    r#"{"type":"code_interpreter_call","id":"code-1","status":"completed",
    "code":"private code","outputs":[{"type":"logs","logs":"private log"}]}"#,
    "code-1"
)]
#[case::custom(
    r#"{"type":"custom_tool_call","id":"custom-1","status":"completed",
    "call_id":"call-1","name":"lookup","input":"private input"}"#,
    "custom-1"
)]
fn private_response_tools(#[case] item: &str, #[case] id: &str) {
    let response = value(&format!(r#"{{"output":[{item}]}}"#));
    let output = private_weave_output("aresponses", &response);
    assert!(output.contains(id));
    assert!(output.contains(r#""status":"completed""#));
}

#[test]
fn the_weave_writer_receives_the_redaction_answer_from_the_request() {
    let config = OpenTelemetryConfig::default();
    let passthrough = map(r#"{
            "litellm_params": {"custom_llm_provider": "anthropic"},
            "additional_args": {"complete_input_dict": {"messages": [{"role": "user", "content": "secret"}]}},
            "standard_logging_object": {"call_type": "anthropic_passthrough"}
        }"#);
    let plain = run(&context(&config, Some("weave_otel")), &passthrough, None).0;
    assert_eq!(plain.get("input.value"), Some(&Value::from("secret")));
    assert_eq!(
        plain.get("llm.input_messages.0.message.role"),
        Some(&Value::from("user"))
    );

    let redacted = map(r#"{
            "litellm_params": {"custom_llm_provider": "anthropic"},
            "additional_args": {"complete_input_dict": {"messages": [{"role": "user", "content": "secret"}]}},
            "standard_callback_dynamic_params": {"turn_off_message_logging": true},
            "standard_logging_object": {"call_type": "anthropic_passthrough"}
        }"#);
    let hidden = run(&context(&config, Some("weave_otel")), &redacted, None).0;
    assert_ne!(hidden.get("input.value"), Some(&Value::from("secret")));
    assert!(!hidden.contains_key("llm.input_messages.0.message.role"));
}
