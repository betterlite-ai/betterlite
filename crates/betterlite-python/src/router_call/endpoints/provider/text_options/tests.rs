#![cfg(test)]

use super::super::{ASYNC_TEXT_ATTEMPT, AttemptScope, TextCompletion};
use super::{
    Duration, FixtureError, Json, LOCAL_MOCK, NativeRouterEndpoints, Python, SocketAddr,
    TEXT_REPLY, TextSession, arguments, assemble_endpoints, call_server, failure, from_assembled,
    get_runtime, prepared_wire, reply, rstest, serve,
};
use crate::moderation::convert::{NativeTextErrorPayload, TextCallWire, body as text_body};
use crate::moderation::text::{TextAnswer, call};
use crate::router_call::convert::NativeErrorPayload;

#[rstest]
#[case::openai("openai/gpt-3.5-turbo-instruct")]
#[case::together("together_ai/model")]
#[case::inception("text-completion-inception/mercury-coder")]
#[case::fireworks("fireworks_ai/llama-v3p1-8b-instruct")]
fn stream_options_reach_provider(
    #[case] model: &str,
    #[values(false, true)] drop_params: bool,
    #[values("text_completion", "atext_completion")] name: &str,
) {
    let options =
        arguments(r#"{"stream_options":{"include_usage":false,"include_obfuscation":true}}"#);
    let mut args = arguments(&format!(
        r#"{{"model":"{model}","prompt":"cat","drop_params":{drop_params}}}"#
    ));
    args.extend(options.clone());
    let (result, _line, _head, body) = call_server(name, args, TEXT_REPLY);
    result.unwrap();
    let sent = arguments(&body);
    assert_eq!(sent.get("stream_options"), options.get("stream_options"));
}

#[rstest]
#[case::inception("text-completion-inception/mercury-coder")]
#[case::openai("openai/gpt-3.5-turbo-instruct")]
#[case::fireworks("fireworks_ai/llama-v3p1-8b-instruct")]
fn restored_limit_reaches_sdk(#[case] model: &str, #[values(false, true)] drop_params: bool) {
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let args = arguments(&format!(
        r#"{{"model":"{model}","prompt":"cat","api_key":"sk-test","api_base":"http://{}/v1","drop_params":{drop_params},"max_completion_tokens":5,"allowed_openai_params":["max_completion_tokens"]}}"#,
        server.address
    ));
    let error = failure("text_completion", args);
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    let payload = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "InternalServerError");
    assert_eq!(payload.status_code, Some(500));
    assert!(payload.message.contains("max_completion_tokens"));
}

#[test]
fn async_buffered_keyword() {
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let endpoints = text_endpoints("public", "together_ai/model", server.address).0;
    let mut args = arguments(r#"{"stream":false,"max_completion_tokens":2}"#);
    args.insert(ASYNC_TEXT_ATTEMPT.to_owned(), Json::Bool(true));
    let scope = AttemptScope::default();
    let operation = TextCompletion("cat");
    let router = &endpoints.single;
    let result = get_runtime().block_on(router.async_call("public", operation, args, &scope));
    let error = result.err().unwrap();
    let payload = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "InternalServerError");
    assert_eq!(payload.status_code, Some(500));
    assert!(payload.message.contains("max_completion_tokens"));
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
}

fn text_endpoints(group: &str, model: &str, address: SocketAddr) -> NativeRouterEndpoints {
    Python::initialize();
    let settings = format!(
        r#"{{"num_retries":0,"model_list":[{{"model_name":"{group}","litellm_params":{{"model":"{model}","api_base":"http://{address}/v1","api_key":"sk-test"}},"model_info":{{"id":"first"}}}}]}}"#
    );
    let (assembled, caches) = assemble_endpoints(&settings);
    let router = from_assembled(assembled, caches).unwrap();
    NativeRouterEndpoints::new(&router).unwrap()
}

#[test]
fn standalone_drops_stream() {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let wire = serde_json::from_str(&format!(
        r#"{{"settings":{{"drop_params":true}},"arguments":{{"model":"together_ai/other","prompt":"cat","api_base":"http://{}/v1","api_key":"sk-test","stream":true,"additional_drop_params":["stream"],"drop_params":false,"reasoning_effort":"low"}}}}"#, server.address
    )).unwrap();
    let answer = get_runtime().block_on(call(&session, wire)).unwrap();
    let sent = arguments(&server.finish().unwrap().body);
    assert!(!sent.contains_key("stream"));
    assert!(!sent.contains_key("reasoning_effort"));
    assert!(matches!(answer, TextAnswer::Text { response } if response.id == "cmpl-1"));
}

#[tokio::test]
async fn standalone_affinity_metadata() {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let wire: TextCallWire = serde_json::from_str(
        r#"{"arguments":{"model":"text-completion-openai/gpt-3.5-turbo-instruct","prompt":"cat","api_base":"http://127.0.0.1:1/v1","api_key":"sk-test","max_completion_tokens":2,"headers":{"Authorization":"private-marker"},"provider_affinity_header":"x-session","metadata":{"session_id":"abc"},"caching":false}}"#
    ).unwrap();
    assert_eq!(format!("{:?}", wire.arguments), "TextArguments { .. }");
    let fields = text_body(&wire.arguments).unwrap();
    assert!(fields.contains_key("metadata"));
    assert!(!fields.contains_key("caching"));
    let error = call(&session, wire).await.err().unwrap();
    let payload = NativeTextErrorPayload::from_class(&error.0);
    assert_eq!(payload.kind, "UnsupportedParamsError");
    assert_eq!(payload.status_code, Some(400));
}

#[rstest]
#[case::mock(r#"{"mock_response":"local","seed":2}"#, LOCAL_MOCK)]
#[case::disabled(r#"{"mock_timeout":false}"#, "{}")]
fn only_active_mocks_remain(#[case] options: &str, #[case] want: &str) {
    let wire = prepared_wire(options);
    assert_eq!(wire.arguments.extra, arguments(want));
}

#[test]
fn drops_stream_flag() {
    let wire = prepared_wire(
        r#"{"model":"together_ai/model","stream":true,"additional_drop_params":["stream"]}"#,
    );
    assert_eq!(wire.arguments.stream, None);
    assert!(wire.arguments.provider_options.params.is_empty());
}

#[rstest]
#[case::direct(r#"{"base_model":"Qwen/Qwen3.6-Plus"}"#)]
#[case::info(r#"{"base_model":null,"model_info":{"base_model":"openai/gpt-oss-20b"}}"#)]
fn endpoint_text_base_model(#[case] hint: &str) {
    let mut args =
        arguments(r#"{"model":"together_ai/other","prompt":"hi","reasoning_effort":"low"}"#);
    args.extend(arguments(hint));
    let (result, _line, _head, body) = call_server("atext_completion", args, TEXT_REPLY);
    result.unwrap();
    let sent = arguments(&body);
    assert_eq!(sent.get("model"), Some(&Json::Text("other".to_owned())));
    assert!(!sent.contains_key("reasoning_effort"));
    assert!(!sent.contains_key("base_model"));
}
