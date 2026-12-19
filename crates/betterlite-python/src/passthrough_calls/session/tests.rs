#![cfg(test)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::PassthroughBody;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use pyo3_async_runtimes::tokio::get_runtime;

use super::{SessionCore, SessionError, logging_state};
use crate::passthrough_calls::convert::{BAD_REQUEST, BAD_REQUEST_STATUS, ErrorPayload, call_args};

const ENVIRONMENT: &str = r#"{"environment": {}}"#;

fn vllm_request(address: &SocketAddr, streaming: bool) -> String {
    // LiteLLM's vLLM passthrough reads any body with a stream key as a streaming call, even stream: false: https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/vllm/passthrough/transformation.py#L12-L13
    let stream_key = if streaming { r#", "stream": true"# } else { "" };
    format!(
        r#"{{"method": "POST", "endpoint": "chat/completions", "model": "vllm/my-model", "custom_llm_provider": "vllm", "api_base": "http://{address}/v1", "json": {{"model": "original"{stream_key}}}}}"#
    )
}

fn call_once(core: &SessionCore, request: &str) -> Result<PassthroughReplyWire, Box<ErrorPayload>> {
    let args = call_args(request, &mut Vec::new()).map_err(|error| {
        Box::new(ErrorPayload::failed(
            BAD_REQUEST,
            Some(BAD_REQUEST_STATUS),
            error.to_string(),
        ))
    })?;
    let reply = get_runtime().block_on(core.call(args))?;
    Ok(PassthroughReplyWire {
        status: reply.status,
        headers: reply.headers,
        body: reply.body,
    })
}

// the reply stays borrowed from the runtime, so the test keeps its three observable parts
struct PassthroughReplyWire {
    status: u16,
    headers: Vec<(String, String)>,
    body: PassthroughBody,
}

// the Authorization the mock received, whatever case the client sent the header name in
fn authorization(head: &str) -> String {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _value)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_name, value)| value.trim().to_owned())
        .expect("the mock received an authorization header")
}

#[test]
fn call_returns_the_upstream_status_headers_and_body() {
    let serving = serve(
        reply("200 OK", &[("x-upstream", "yes")], "pong"),
        Duration::ZERO,
    )
    .unwrap();
    let core = SessionCore::build(ENVIRONMENT).unwrap();
    let reply = call_once(&core, &vllm_request(&serving.address, false)).unwrap();
    assert_eq!(reply.status, 200);
    let upstream = reply
        .headers
        .iter()
        .find(|(name, _value)| name.eq_ignore_ascii_case("x-upstream"));
    assert_eq!(upstream.map(|(_name, value)| value.as_str()), Some("yes"));
    let PassthroughBody::Full(body) = reply.body else {
        panic!("a non-streaming request answers with the whole body");
    };
    assert_eq!(&body[..], b"pong");
    let sent = serving.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(
        sent.head.contains("content-type: application/json"),
        "{}",
        sent.head
    );
}

#[test]
fn call_reports_an_upstream_error_with_its_status_and_body() {
    let answer = reply("404 Not Found", &[], r#"{"error": "missing"}"#);
    let serving = serve(answer, Duration::ZERO).unwrap();
    let core = SessionCore::build(ENVIRONMENT).unwrap();
    let error = call_once(&core, &vllm_request(&serving.address, false))
        .err()
        .unwrap();
    assert_eq!(error.kind, "APIError");
    assert_eq!(error.status_code, Some(404));
    assert_eq!(error.message, r#"{"error": "missing"}"#);
    let expected_body: JsonValue = serde_json::from_str(r#"{"error": "missing"}"#).unwrap();
    assert_eq!(error.body, Some(expected_body));
}

#[test]
fn call_refuses_a_model_no_provider_serves() {
    let request = r#"{"method": "GET", "endpoint": "models", "model": "unknown-model"}"#;
    let core = SessionCore::build(ENVIRONMENT).unwrap();
    let error = call_once(&core, request).err().unwrap();
    assert_eq!(error.kind, "BadRequestError");
    assert_eq!(error.status_code, Some(400));
}

#[test]
fn call_uses_the_session_environment() {
    let serving = serve(reply("200 fixture", &[], "pong"), Duration::ZERO).unwrap();
    let base = format!("http://{}/api/v1", serving.address);
    let session = format!(
        r#"{{"environment": {{"GIGACHAT_API_BASE": "{base}", "GIGACHAT_ACCESS_TOKEN": "session-token"}}}}"#
    );
    let core = SessionCore::build(&session).unwrap();
    let request =
        r#"{"method": "POST", "endpoint": "chat/completions", "model": "gigachat/GigaChat"}"#;
    let reply = call_once(&core, request).unwrap();
    assert_eq!(reply.status, 200);
    let sent = serving.finish().unwrap();
    assert_eq!(sent.line, "POST /api/v1/chat/completions HTTP/1.1");
    assert!(sent.head.contains("authorization: Bearer session-token"));
}

#[test]
fn call_signs_bedrock_with_the_session_token() {
    let serving = serve(reply("200 fixture", &[], "pong"), Duration::ZERO).unwrap();
    let session = format!(
        r#"{{"environment": {{"AWS_BEARER_TOKEN_BEDROCK": "session-token", "AWS_BEDROCK_RUNTIME_ENDPOINT": "http://{}"}}}}"#,
        serving.address
    );
    let core = SessionCore::build(&session).unwrap();
    let request = r#"{"method": "POST", "endpoint": "model/anthropic.claude-3-haiku/invoke", "model": "bedrock/anthropic.claude-3-haiku", "custom_llm_provider": "bedrock"}"#;
    let reply = call_once(&core, request).unwrap();
    assert_eq!(reply.status, 200);
    let sent = serving.finish().unwrap();
    assert_eq!(
        sent.line,
        "POST /model/anthropic.claude-3-haiku/invoke HTTP/1.1"
    );
    assert!(sent.head.contains("authorization: Bearer session-token"));
}

#[test]
fn call_signs_bedrock_with_the_session_keys() {
    let serving = serve(reply("200 fixture", &[], "pong"), Duration::ZERO).unwrap();
    let session = format!(
        r#"{{"environment": {{"AWS_ACCESS_KEY_ID": "AKIDSESSION", "AWS_SECRET_ACCESS_KEY": "session-secret", "AWS_REGION_NAME": "us-east-1", "AWS_BEDROCK_RUNTIME_ENDPOINT": "http://{}", "AWS_EC2_METADATA_DISABLED": "true"}}}}"#,
        serving.address
    );
    let core = SessionCore::build(&session).unwrap();
    let request = r#"{"method": "POST", "endpoint": "model/anthropic.claude-3-haiku/invoke", "model": "bedrock/anthropic.claude-3-haiku", "custom_llm_provider": "bedrock"}"#;
    let reply = call_once(&core, request).unwrap();
    assert_eq!(reply.status, 200);
    let sent = serving.finish().unwrap();
    assert_eq!(
        sent.line,
        "POST /model/anthropic.claude-3-haiku/invoke HTTP/1.1"
    );
    let signed = authorization(&sent.head);
    assert!(
        signed.starts_with("AWS4-HMAC-SHA256 Credential=AKIDSESSION/"),
        "{signed}"
    );
    assert!(
        signed.contains("/us-east-1/bedrock/aws4_request"),
        "{signed}"
    );
}

#[test]
fn call_signs_bedrock_with_litellm_params_keys() {
    let serving = serve(reply("200 fixture", &[], "pong"), Duration::ZERO).unwrap();
    let session = format!(
        r#"{{"environment": {{"AWS_BEDROCK_RUNTIME_ENDPOINT": "http://{}", "AWS_EC2_METADATA_DISABLED": "true"}}}}"#,
        serving.address
    );
    let core = SessionCore::build(&session).unwrap();
    let request = r#"{"method": "POST", "endpoint": "model/anthropic.claude-3-haiku/invoke", "model": "bedrock/anthropic.claude-3-haiku", "custom_llm_provider": "bedrock", "aws_access_key_id": "AKIAPARAM", "aws_secret_access_key": "param-secret"}"#;
    let reply = call_once(&core, request).unwrap();
    assert_eq!(reply.status, 200);
    let sent = serving.finish().unwrap();
    let signed = authorization(&sent.head);
    assert!(
        signed.starts_with("AWS4-HMAC-SHA256 Credential=AKIAPARAM/"),
        "{signed}"
    );
}

#[test]
fn call_refuses_an_invalid_mantle_region() {
    let session = r#"{"environment": {"BEDROCK_MANTLE_REGION": "Not_A_Region"}}"#;
    let core = SessionCore::build(session).unwrap();
    let request = r#"{"method": "POST", "endpoint": "chat/completions", "model": "bedrock_mantle/openai.gpt-oss-120b", "custom_llm_provider": "bedrock_mantle"}"#;
    let error = call_once(&core, request).err().unwrap();
    assert_eq!(error.kind, "BadRequestError");
    assert_eq!(error.status_code, Some(400));
}

#[test]
fn build_reads_the_session_environment() {
    SessionCore::build("{}").unwrap();
    SessionCore::build(r#"{"environment": {"HTTPS_PROXY": "http://proxy.example:3128"}}"#).unwrap();
}

// llm_passthrough_route builds a session per call, so two calls start with two chains and two IAM caches
#[test]
fn each_built_session_gets_a_new_chain() {
    let first = SessionCore::build(ENVIRONMENT).unwrap();
    let second = SessionCore::build(ENVIRONMENT).unwrap();
    assert!(!Arc::ptr_eq(&first.ports.aws, &second.ports.aws));
}

#[test]
fn build_refuses_a_text_that_is_not_a_session() {
    let error = SessionCore::build("not a session").err().unwrap();
    assert!(matches!(error, SessionError::Json(_)));
}

#[test]
fn logging_state_names_the_model_and_the_call_type() {
    let log = logging_state("vllm/my-model").unwrap();
    assert_eq!(log.state.model, "vllm/my-model");
    assert_eq!(log.state.call_type, "passthrough");
    assert_eq!(log.state.messages, None);
    assert_eq!(log.state.stream, None);
    assert!(!log.state.litellm_call_id.is_empty());
    assert!(!log.state.litellm_trace_id.is_empty());
    // the default settings keep request correlation out of the context, so the built one stays empty
    assert_eq!(log.correlation, CorrelationContext::default());
    assert!(log.success.is_none());
}
