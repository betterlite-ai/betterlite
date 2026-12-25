use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_prompts::arguments::json::Json;

use crate::operation::{ChatOperation, OperationRequest};
use crate::provider::Provider;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::gateway::TEXT_COMPLETION_ROUTE;

use super::{NO_SETTINGS, body_of, catalog, chat, deployment, server_runtime};

// a streamed chat operation over a request the test writes, for the stream usage policy's cases
fn streamed_chat(source: &[u8]) -> OperationRequest {
    let request = ChatRequest::parse(source).expect("the chat request");
    OperationRequest::Stream(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }))
}

// the text route's streaming marker, named before the provider call the streaming path sends
fn mark_text_route(request: &mut OperationRequest) {
    let OperationRequest::Stream(operation) = request else {
        panic!("only a stream reaches the text route");
    };
    operation.request.passthrough.insert(
        String::from(TEXT_COMPLETION_ROUTE),
        serde_json::Value::Bool(true),
    );
}

// atext_completion never adds stream usage, so a /v1/completions stream keeps whatever its caller chose.
#[test]
fn a_text_route_stream_keeps_the_callers_stream_usage_choice() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let provider = Provider::SelfHosted(SelfHosted::HostedVllm);
    let mut chosen = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    );
    mark_text_route(&mut chosen);
    let prepared = provider
        .prepare(&chosen, &built, &catalog())
        .expect("the prepared text stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        panic!("the caller's stream options stay: {body:?}");
    };
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(false)));
    assert_eq!(options.len(), 1);
    let mut absent = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    );
    mark_text_route(&mut absent);
    let absent_stream = provider
        .prepare(&absent, &built, &catalog())
        .expect("the prepared text stream");
    let absent_body = body_of(&absent_stream);
    assert!(
        absent_body.get("stream_options").is_none(),
        "{absent_body:?}"
    );
}

// general_settings.always_include_stream_usage false turns the proxy's own usage request off.
#[test]
fn always_include_stream_usage_off_keeps_a_chat_stream_quiet() {
    let runtime = server_runtime(
        "general_settings:\n  always_include_stream_usage: false\n",
        &[],
    );
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&chat(None, true), &built, &catalog())
        .expect("the prepared stream");
    let body = body_of(&prepared);
    assert!(body.get("stream_options").is_none(), "{body:?}");
}

// always_include_stream_usage true asks every stream for usage, even on the text route, but keeps an explicit false.
#[test]
fn always_include_stream_usage_on_asks_every_stream() {
    let runtime = server_runtime(
        "general_settings:\n  always_include_stream_usage: true\n",
        &[],
    );
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let provider = Provider::SelfHosted(SelfHosted::HostedVllm);
    let prepared = provider
        .prepare(&chat(None, true), &built, &catalog())
        .expect("the prepared chat stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        panic!("the chat stream asks for usage: {body:?}");
    };
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(true)));
    let mut absent = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    );
    mark_text_route(&mut absent);
    let text_stream = provider
        .prepare(&absent, &built, &catalog())
        .expect("the prepared text stream");
    let text_body = body_of(&text_stream);
    let Some(Json::Object(text_options)) = text_body.get("stream_options") else {
        panic!("the text stream asks for usage too: {text_body:?}");
    };
    assert_eq!(text_options.get("include_usage"), Some(&Json::Bool(true)));
    let chosen = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    );
    let chosen_stream = provider
        .prepare(&chosen, &built, &catalog())
        .expect("the prepared chosen stream");
    let chosen_body = body_of(&chosen_stream);
    let Some(Json::Object(chosen_options)) = chosen_body.get("stream_options") else {
        panic!("the caller's options stay: {chosen_body:?}");
    };
    assert_eq!(
        chosen_options.get("include_usage"),
        Some(&Json::Bool(false))
    );
}

// an empty options object carries no include_usage, so the proxy fills it in on the chat and the text route.
#[test]
fn an_empty_stream_options_object_takes_usage_under_always_include() {
    let runtime = server_runtime(
        "general_settings:\n  always_include_stream_usage: true\n",
        &[],
    );
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let provider = Provider::SelfHosted(SelfHosted::HostedVllm);
    let empty = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{}}"#,
    );
    let prepared = provider
        .prepare(&empty, &built, &catalog())
        .expect("the prepared empty-options stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        panic!("an empty options object asks for usage: {body:?}");
    };
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(true)));
    let mut empty_text = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{}}"#,
    );
    mark_text_route(&mut empty_text);
    let empty_text_stream = provider
        .prepare(&empty_text, &built, &catalog())
        .expect("the prepared empty-options text stream");
    let empty_text_body = body_of(&empty_text_stream);
    let Some(Json::Object(empty_text_options)) = empty_text_body.get("stream_options") else {
        panic!("the text route fills the empty object too: {empty_text_body:?}");
    };
    assert_eq!(
        empty_text_options.get("include_usage"),
        Some(&Json::Bool(true))
    );
}

// an explicit false is the caller's own choice, so always_include_stream_usage leaves it alone on the text route.
#[test]
fn an_explicit_false_survives_always_include_on_the_text_route() {
    let runtime = server_runtime(
        "general_settings:\n  always_include_stream_usage: true\n",
        &[],
    );
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let provider = Provider::SelfHosted(SelfHosted::HostedVllm);
    let mut chosen = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    );
    mark_text_route(&mut chosen);
    let prepared = provider
        .prepare(&chosen, &built, &catalog())
        .expect("the prepared chosen text stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        panic!("the text caller's options stay: {body:?}");
    };
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(false)));
}

// get_optional_params applies the deployment's additional_drop_params to the options the proxy added.
#[test]
fn a_deployment_drop_removes_the_injected_stream_options() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let mut built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    built.additional_drop_params = vec![String::from("stream_options")];
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&chat(None, true), &built, &catalog())
        .expect("the prepared stream");
    let body = body_of(&prepared);
    assert!(body.get("stream_options").is_none(), "{body:?}");
}

// the call's own additional_drop_params drops the injected options the same way.
#[test]
fn a_request_drop_removes_the_injected_stream_options() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let request = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"additional_drop_params":["stream_options"]}"#,
    );
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&request, &built, &catalog())
        .expect("the prepared stream");
    let body = body_of(&prepared);
    assert!(body.get("stream_options").is_none(), "{body:?}");
    assert!(!body.contains_key("additional_drop_params"), "{body:?}");
}
