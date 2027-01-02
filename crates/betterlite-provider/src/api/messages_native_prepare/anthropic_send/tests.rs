#![cfg(test)]

mod cache_injection;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_anthropic::credentials::{ANTHROPIC_VERSION, AnthropicSettings};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_config::types::ProxyTrust;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_native_call::error::{
    MessagesNativeCallError, NativeMessagesFailure,
};
use betterlite_core::api::messages_native_call::metadata::MetadataError;
use betterlite_core::api::messages_native_call::seams::{NativeMessagesCall, NativeMessagesTarget};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_prepare::error::MessagesPrepareError;
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_test_ports::refused_port::RefusedPort;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::failure::{FailureContext, MessagesFailure};
use super::host::AnthropicMessagesHost;
use super::live_target::LiveAnthropicTarget;
use super::request::{RequestError, deadline, forwarded_headers};
use super::send::{AnthropicTarget, MessagesTarget as _, TargetCall};

const MESSAGES: &str = r#"[{"role":"user","content":"hi"}]"#;
const ANSWER: &str = r#"{"type":"message"}"#;

pub(super) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the expected JSON parses")
}

fn redactor() -> Redactor {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds")
}

fn context(redactor: &Redactor) -> FailureContext<'_> {
    FailureContext {
        model: "claude-sonnet-4-5",
        provider: Some("anthropic"),
        redactor,
    }
}

fn raw_class(status: u16) -> ErrorClass {
    let raw = RawException {
        model: "claude-sonnet-4-5".to_owned(),
        custom_llm_provider: "anthropic".to_owned(),
        error_str: "boom".to_owned(),
        status_code: Some(status),
        status_code_is_synthesized: false,
        message: Some("boom".to_owned()),
        body: None,
        exception_type: "AnthropicError".to_owned(),
    };
    dispatch(&DispatchInput::Raw(Box::new(raw)), &redactor())
}

// The Copilot tests share this fixture and still pass their unused Anthropic base.
pub(super) fn host(_base: &str) -> AnthropicMessagesHost {
    let environment = BTreeMap::new();
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &environment).expect("the proxy resolves");
    AnthropicMessagesHost {
        client: ProxiedClient::outbound(&Arc::new(policy)).expect("the client builds"),
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds"),
        catalog: Arc::new(ModelCatalog::default()),
        map: Arc::new(ModelCostMap::parse(b"{}").expect("the cost map parses")),
        source: Arc::new(RawCatalog::new()),
        packaged: Arc::default(),
        patterns: Arc::new(CandidatePatterns::new().expect("the patterns build")),
        provider_catalog: Catalog::new(),
        environment,
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        credentials: GlobalCredentials::default(),
        hf: HfConfigClient {
            client: NoHfConfig,
            base_url: HF_CONFIG_BASE_URL.to_owned(),
        },
        budgets: Budgets::default(),
    }
}

async fn send(
    base: &str,
    request: NativeMessagesCall<()>,
) -> Result<MessagesEntryResult, MessagesFailure> {
    let settings = AnthropicSettings {
        api_key: None,
        auth_token: None,
        api_base: base.to_owned(),
        use_bearer_for_custom_base: false,
        anthropic_version: ANTHROPIC_VERSION.to_owned(),
    };
    host(base)
        .send_to(
            request,
            &AnthropicTarget {
                settings: &settings,
            },
        )
        .await
}

pub(super) fn call(stream: bool) -> NativeMessagesCall<()> {
    NativeMessagesCall {
        target: NativeMessagesTarget::Provider(()),
        model: "claude-sonnet-4-5".to_owned(),
        messages: serde_json::from_str(MESSAGES).expect("the messages parse"),
        optional_request_params: serde_json::from_str(r#"{"max_tokens":16}"#)
            .expect("the params parse"),
        api_base: None,
        provider_api_base: None,
        api_key: Some(SecretString::from("sk-test")),
        client: None,
        custom_llm_provider: "anthropic".to_owned(),
        stream,
        is_async: false,
        kwargs: IndexMap::new(),
    }
}

pub(super) fn base(address: SocketAddr) -> String {
    format!("http://{address}")
}

pub(super) fn header(request: &Request, name: &str) -> Option<String> {
    request
        .head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| {
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
}

pub(super) fn body(request: &Request) -> Json {
    serde_json::from_str(&request.body).expect("the request body is JSON")
}

pub(super) fn assert_header(request: &Request, name: &str, value: &str) {
    let actual = header(request, name);
    assert_eq!(actual.as_deref(), Some(value));
}

fn streamed(parts: &[&[u8]]) -> Vec<u8> {
    let mut answer = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n".to_vec();
    for part in parts {
        answer.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        answer.extend_from_slice(part);
        answer.extend_from_slice(b"\r\n");
    }
    answer
}

fn chunked(parts: &[&[u8]]) -> Vec<u8> {
    let mut answer = streamed(parts);
    answer.extend_from_slice(b"0\r\n\r\n");
    answer
}

// the first chunks arrive, then a chunk size hyper cannot read ends the body with an error
fn broken(parts: &[&[u8]]) -> Vec<u8> {
    let mut answer = streamed(parts);
    answer.extend_from_slice(b"zz\r\n");
    answer
}

#[tokio::test]
async fn send_posts_the_transformed_request_with_the_anthropic_headers() {
    let serving = serve(reply("200 OK", &[], ANSWER), Duration::ZERO).expect("the fixture serves");
    let endpoint = &base(serving.address);
    let Ok(MessagesEntryResult::Response(answer)) = send(endpoint, call(false)).await else {
        panic!("a non-stream send answers with its body");
    };
    let request = serving.finish().expect("the fixture reads the request");
    assert_eq!(request.line, "POST /v1/messages HTTP/1.1");
    assert_eq!(header(&request, "x-api-key").as_deref(), Some("sk-test"));
    assert_eq!(
        header(&request, "anthropic-version").as_deref(),
        Some("2023-06-01")
    );
    assert_eq!(
        header(&request, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        body(&request),
        json(
            r#"{"messages":[{"role":"user","content":"hi"}],"max_tokens":16,"model":"claude-sonnet-4-5"}"#
        )
    );
    assert_eq!(answer, json(ANSWER));
}

// additional_drop_params removes the named optional params before the transform (llm_http_handler.py L2191-L2198).
#[tokio::test]
async fn send_drops_the_named_optional_params() {
    let serving = serve(reply("200 OK", &[], ANSWER), Duration::ZERO).expect("the fixture serves");
    let endpoint = &base(serving.address);
    let mut call = call(false);
    call.optional_request_params = serde_json::from_str(
        r#"{"max_tokens":16,"system":"be brief","tools":[{"name":"lookup","input_schema":{"type":"object"},"input_examples":[{"q":"x"}]}]}"#,
    )
    .expect("the params parse");
    call.kwargs =
        serde_json::from_str(r#"{"additional_drop_params":["system","tools[*].input_examples"]}"#)
            .expect("the kwargs parse");
    send(endpoint, call).await.expect("the send succeeds");
    let request = serving.finish().expect("the fixture reads the request");
    let Json::Object(posted) = body(&request) else {
        panic!("the request body is an object");
    };
    assert!(!posted.contains_key("system"));
    let tools = json(r#"[{"name":"lookup","input_schema":{"type":"object"}}]"#);
    assert_eq!(posted.get("tools"), Some(&tools));
}

#[tokio::test]
async fn send_refuses_a_drop_list_that_is_not_names() {
    let endpoint = "http://127.0.0.1:9";
    let mut call = call(false);
    call.kwargs =
        serde_json::from_str(r#"{"additional_drop_params":"system"}"#).expect("the kwargs parse");
    let Err(failure) = send(endpoint, call).await else {
        panic!("a string drop list is refused");
    };
    assert_eq!(failure.class, "Exception");
    assert!(failure.message.contains("additional_drop_params"));
}

#[tokio::test]
async fn send_carries_the_caller_and_provider_scoped_headers() {
    let serving = serve(reply("200 OK", &[], "{}"), Duration::ZERO).expect("the fixture serves");
    let endpoint = &base(serving.address);
    let mut call = call(false);
    call.kwargs = serde_json::from_str(
        r#"{"headers":{"x-caller":"caller"},"extra_headers":{"x-extra":"extra"},"provider_specific_header":[{"custom_llm_provider":"openai","extra_headers":{"x-other":"other"}},{"custom_llm_provider":"anthropic","extra_headers":{"x-org":"1"}}]}"#,
    )
    .expect("the kwargs parse");
    send(endpoint, call).await.expect("the send succeeds");
    let request = serving.finish().expect("the fixture reads the request");
    assert_eq!(header(&request, "x-caller").as_deref(), Some("caller"));
    assert_eq!(header(&request, "x-extra").as_deref(), Some("extra"));
    assert_eq!(header(&request, "x-org").as_deref(), Some("1"));
    assert_eq!(header(&request, "x-other"), None);
}

#[tokio::test]
async fn send_accepts_a_caller_supplied_api_key_header() {
    let serving = serve(reply("200 OK", &[], "{}"), Duration::ZERO).expect("the fixture serves");
    let endpoint = &base(serving.address);
    let mut call = call(false);
    call.api_key = None;
    call.kwargs = serde_json::from_str(r#"{"headers":{"x-api-key":"from-header"}}"#)
        .expect("the kwargs parse");
    send(endpoint, call)
        .await
        .expect("the caller header stands in");
    let request = serving.finish().expect("the fixture reads the request");
    assert_eq!(
        header(&request, "x-api-key").as_deref(),
        Some("from-header")
    );
}

#[tokio::test]
async fn send_refuses_a_call_without_any_anthropic_credential() {
    let endpoint = "http://127.0.0.1:9";
    let mut call = call(false);
    call.api_key = None;
    let Err(failure) = send(endpoint, call).await else {
        panic!("a call without a credential is refused");
    };
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
    assert!(failure.message.contains("Missing Anthropic API Key"));
    assert_eq!(failure.provider.as_deref(), Some("anthropic"));
    assert_eq!(failure.model.as_deref(), Some("claude-sonnet-4-5"));
}

#[tokio::test]
async fn send_maps_a_4xx_reply_to_its_class() {
    let serving = serve(
        reply(
            "401 Unauthorized",
            &[],
            r#"{"type":"error","error":{"type":"authentication_error"}}"#,
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let endpoint = &base(serving.address);
    let Err(failure) = send(endpoint, call(false)).await else {
        panic!("a 401 is a failure");
    };
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
    assert_eq!(failure.provider.as_deref(), Some("anthropic"));
    assert_eq!(failure.model.as_deref(), Some("claude-sonnet-4-5"));
    serving.finish().expect("the fixture reads the request");
}

// A connection nothing answers is the synthesized 500 LiteLLM's post helper raises.
#[tokio::test]
async fn send_maps_a_refused_connection_to_internal_server_error() {
    let refused = RefusedPort::bind().expect("a refused port");
    let address = refused.address;
    let endpoint = &format!("http://{address}");
    let Err(failure) = send(endpoint, call(false)).await else {
        panic!("a refused connection is a failure");
    };
    assert_eq!(failure.class, "InternalServerError");
    assert_eq!(failure.status, Some(500));
}

// LiteLLM's post helper strips the thinking blocks and retries a 400 invalid thinking signature; the moved send keeps one attempt.
#[tokio::test]
async fn send_does_not_retry_an_invalid_thinking_400() {
    let serving = serve(
        reply("400 Bad Request", &[], "invalid thinking signature"),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let endpoint = &base(serving.address);
    let mut call = call(false);
    call.kwargs = serde_json::from_str(r#"{"timeout":1}"#).expect("the kwargs parse");
    let Err(failure) = send(endpoint, call).await else {
        panic!("a 400 is a failure");
    };
    assert_eq!(failure.class, "BadRequestError");
    assert_eq!(failure.status, Some(400));
    serving.finish().expect("the fixture reads the request");
}

#[tokio::test]
async fn send_maps_a_4xx_stream_to_its_class_before_any_chunk() {
    let serving = serve(
        reply("429 Too Many Requests", &[], "rate limited"),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let endpoint = &base(serving.address);
    let Err(failure) = send(endpoint, call(true)).await else {
        panic!("a 429 is a failure");
    };
    assert_eq!(failure.class, "RateLimitError");
    assert_eq!(failure.status, Some(429));
    serving.finish().expect("the fixture reads the request");
}

#[tokio::test]
async fn send_streams_the_upstream_bytes_in_order() {
    let first = b"event: message_start\ndata: {}\n\n";
    let second = b"event: message_stop\ndata: {}\n\n";
    let serving = serve(chunked(&[first, second]), Duration::ZERO).expect("the fixture serves");
    let endpoint = &base(serving.address);
    let Ok(MessagesEntryResult::Stream(mut stream)) = send(endpoint, call(true)).await else {
        panic!("a 200 stream answers with its bytes");
    };
    let mut chunks = Vec::new();
    while let Some(bytes) = stream.next_chunk().await.expect("the stream reads") {
        chunks.push(bytes);
    }
    let joined: Vec<u8> = chunks.concat();
    let expected: Vec<u8> = [first.as_slice(), second.as_slice()].concat();
    assert_eq!(joined, expected);
    serving.finish().expect("the fixture reads the request");
}

#[tokio::test]
async fn send_raises_a_mid_stream_body_failure_as_internal_server_error() {
    let first = b"event: message_start\ndata: {}\n\n";
    let serving = serve(broken(&[first]), Duration::ZERO).expect("the fixture serves");
    let endpoint = &base(serving.address);
    let Ok(MessagesEntryResult::Stream(mut stream)) = send(endpoint, call(true)).await else {
        panic!("a 200 stream answers with its bytes");
    };
    let mut chunks = Vec::new();
    let error = loop {
        match stream.next_chunk().await {
            Ok(Some(bytes)) => chunks.push(bytes),
            Ok(None) => panic!("a body that breaks mid-stream does not end cleanly"),
            Err(error) => break error,
        }
    };
    let MessagesExecuteError::Raised(raised) = error else {
        panic!("a body failure becomes the stream's raised exception");
    };
    assert_eq!(raised.class, "InternalServerError");
    assert_eq!(raised.status, Some(500));
    assert_eq!(chunks.concat(), first.as_slice());
    serving.finish().expect("the fixture reads the request");
}

#[rstest]
#[case::negative_number(r#"{"timeout":-1}"#, "timeout")]
#[case::negative_text(r#"{"request_timeout":"-2"}"#, "request_timeout")]
#[case::not_a_number(r#"{"stream_timeout":"soon"}"#, "stream_timeout")]
#[case::boolean(r#"{"timeout":true}"#, "timeout")]
fn request_deadline_refuses_a_value_it_cannot_read(#[case] text: &str, #[case] kwarg: &str) {
    let kwargs: IndexMap<String, Json> = serde_json::from_str(text).expect("the kwargs parse");
    let refused = deadline(&kwargs, true).expect_err("the value is refused");
    assert!(matches!(refused, RequestError::Timeout(name) if name == kwarg));
}

#[test]
fn request_deadline_defaults_to_six_hundred_seconds() {
    let kwargs: IndexMap<String, Json> = serde_json::from_str("{}").expect("the kwargs parse");
    assert_eq!(deadline(&kwargs, false).unwrap(), Duration::from_secs(600));
}

#[test]
fn request_deadline_prefers_timeout_over_request_timeout() {
    let kwargs: IndexMap<String, Json> =
        serde_json::from_str(r#"{"timeout":"0.5","request_timeout":9}"#).expect("the kwargs parse");
    assert_eq!(
        deadline(&kwargs, false).unwrap(),
        Duration::from_millis(500)
    );
}

#[test]
fn request_deadline_reads_request_timeout_alone() {
    let kwargs: IndexMap<String, Json> =
        serde_json::from_str(r#"{"request_timeout":9}"#).expect("the kwargs parse");
    assert_eq!(deadline(&kwargs, false).unwrap(), Duration::from_secs(9));
}

#[test]
fn request_deadline_ignores_stream_timeout_off_stream() {
    let kwargs: IndexMap<String, Json> =
        serde_json::from_str(r#"{"stream_timeout":1}"#).expect("the kwargs parse");
    assert_eq!(deadline(&kwargs, false).unwrap(), Duration::from_secs(600));
}

#[test]
fn request_deadline_uses_stream_timeout_on_stream() {
    let kwargs: IndexMap<String, Json> =
        serde_json::from_str(r#"{"stream_timeout":1,"timeout":2}"#).expect("the kwargs parse");
    assert_eq!(deadline(&kwargs, true).unwrap(), Duration::from_secs(1));
}

#[test]
fn request_forwarded_headers_merge_the_provider_scoped_entries_last() {
    let kwargs: IndexMap<String, Json> = serde_json::from_str(
        r#"{"headers":{"x-a":"caller","x-shared":"caller"},"extra_headers":{"x-b":"extra"},"provider_specific_header":[{"custom_llm_provider":"openai","extra_headers":{"x-o":"openai"}},{"custom_llm_provider":"anthropic, vertex","extra_headers":{"x-shared":"provider","x-org":"1"}}]}"#,
    )
    .expect("the kwargs parse");
    let headers = forwarded_headers(&kwargs, "anthropic").unwrap();
    assert_eq!(headers.get("x-a").map(String::as_str), Some("caller"));
    assert_eq!(headers.get("x-b").map(String::as_str), Some("extra"));
    assert_eq!(headers.get("x-org").map(String::as_str), Some("1"));
    assert_eq!(
        headers.get("x-shared").map(String::as_str),
        Some("provider")
    );
    assert!(!headers.contains_key("x-o"));
}

#[test]
fn error_header_kwargs_must_hold_string_headers() {
    let not_an_object: IndexMap<String, Json> =
        serde_json::from_str(r#"{"headers":["x-a"]}"#).expect("the kwargs parse");
    let message = forwarded_headers(&not_an_object, "anthropic")
        .unwrap_err()
        .to_string();
    assert!(message.starts_with("the headers kwarg must be an object of string headers:"));
    assert!(message.contains("expected a map"));

    let not_a_string: IndexMap<String, Json> =
        serde_json::from_str(r#"{"extra_headers":{"x-org":1}}"#).expect("the kwargs parse");
    let refused = forwarded_headers(&not_a_string, "anthropic")
        .unwrap_err()
        .to_string();
    assert!(refused.starts_with("the extra_headers kwarg must be an object of string headers:"));
    assert!(refused.contains("expected a string"));
}

#[test]
fn error_status_401_is_the_authentication_class() {
    let redactor = redactor();
    let failure = context(&redactor).status(
        401,
        r#"{"type":"error","error":{"type":"authentication_error"}}"#,
    );
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
    assert_eq!(failure.provider.as_deref(), Some("anthropic"));
}

#[test]
fn error_status_429_is_the_rate_limit_class() {
    let redactor = redactor();
    let failure = context(&redactor).status(429, "rate limited");
    assert_eq!(failure.class, "RateLimitError");
    assert_eq!(failure.status, Some(429));
}

#[test]
fn error_status_529_is_the_internal_server_class() {
    let redactor = redactor();
    let failure = context(&redactor).status(529, "overloaded");
    assert_eq!(failure.class, "InternalServerError");
    // LiteLLM maps Anthropic's 529 onto InternalServerError, whose own status is 500.
    assert_eq!(failure.status, Some(500));
}

#[test]
fn error_transform_missing_max_tokens_is_a_400() {
    let redactor = redactor();
    let failure = context(&redactor).transform(&TransformError::MissingMaxTokens);
    assert_eq!(failure.class, "BadRequestError");
    assert_eq!(failure.status, Some(400));
}

#[test]
fn error_transform_json_is_a_500() {
    let redactor = redactor();
    let encoding = serde_json::from_str::<Json>("{").unwrap_err();
    let failure = context(&redactor).transform(&TransformError::Json(encoding));
    assert_eq!(failure.class, "InternalServerError");
    assert_eq!(failure.status, Some(500));
}

#[test]
fn error_missing_credential_is_authentication_401() {
    let redactor = redactor();
    let failure = context(&redactor).prepare(&MessagesPrepareError::MissingCredential);
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
}

#[test]
fn error_resolution_missing_provider_is_a_400() {
    let redactor = redactor();
    let error = ResolutionError::MissingProvider {
        model: "who".to_owned(),
    };
    let failure = context(&redactor).resolution(&error);
    assert_eq!(failure.class, "BadRequestError");
    assert_eq!(failure.status, Some(400));
}

#[test]
fn error_native_failure_keeps_its_class_and_status() {
    let redactor = redactor();
    let native = NativeMessagesFailure {
        class: "BadRequestError".to_owned(),
        message: "bad".to_owned(),
        status: Some(400),
        kind: None,
        param: None,
        code: None,
    };
    let failure = context(&redactor).call(&MessagesNativeCallError::Native(Box::new(native)));
    assert_eq!(failure.class, "BadRequestError");
    assert_eq!(failure.message, "bad");
}

#[test]
fn error_raised_exception_keeps_its_class() {
    let redactor = redactor();
    let raised = RaisedException {
        class: "InternalServerError".to_owned(),
        message: "stream broke".to_owned(),
        status: Some(500),
        kind: None,
        param: None,
        code: None,
    };
    let failure = context(&redactor).execute(&MessagesExecuteError::Raised(Box::new(raised)));
    assert_eq!(failure.class, "InternalServerError");
    assert_eq!(failure.message, "stream broke");
}

#[test]
fn error_classified_class_keeps_its_message() {
    let redactor = redactor();
    let class = raw_class(401);
    let failure = context(&redactor).execute(&MessagesExecuteError::Classified(Box::new(class)));
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
}

#[test]
fn error_unrepresentable_names_the_field() {
    let redactor = redactor();
    let failure =
        context(&redactor).call(&MessagesNativeCallError::Unrepresentable { field: "top_p" });
    assert_eq!(failure.class, "Exception");
    assert!(failure.message.contains("top_p"));
}

#[test]
fn error_bypassed_call_is_refused() {
    let redactor = redactor();
    let failure = context(&redactor).dispatch(&MessagesDispatchError::Bypassed);
    assert_eq!(failure.class, "Exception");
}

#[test]
fn error_metadata_failure_carries_the_call_context() {
    let redactor = redactor();
    let error = MessagesNativeCallError::Metadata(MetadataError::NotAnObject);
    let failure = context(&redactor).call(&error);
    assert_eq!(failure.class, "Exception");
    assert_eq!(failure.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(failure.provider.as_deref(), Some("anthropic"));
}

#[test]
fn error_plain_failure_names_the_exception_class() {
    let failure = MessagesFailure::plain("boom".to_owned());
    assert_eq!(failure.class, "Exception");
    assert_eq!(failure.message, "boom");
    assert_eq!(failure.status, None);
    assert_eq!(failure.model, None);
    assert_eq!(failure.provider, None);
}

#[rstest]
#[case::explicit(Some("call"), None, Some("https://call"), &[], "https://call/v1/messages")]
#[case::empty_key(Some(""), None, Some("https://call"), &[], "https://call/v1/messages")]
#[case::header(None, Some("X-Api-Key"), None, &["ANTHROPIC_API_BASE"], "https://vault/v1/messages")]
#[case::authorization(None, Some("Authorization"), Some(""), &["ANTHROPIC_API_BASE"], "https://vault/v1/messages")]
#[case::managed(None, None, None, &["ANTHROPIC_API_KEY", "ANTHROPIC_API_BASE"], "https://vault/v1/messages")]
#[case::explicit_key(Some("call"), None, None, &["ANTHROPIC_API_BASE"], "https://vault/v1/messages")]
#[tokio::test]
async fn live_target_reads(
    #[case] key: Option<&str>,
    #[case] header: Option<&str>,
    #[case] api_base: Option<&str>,
    #[case] reads: &[&str],
    #[case] expected_url: &str,
) {
    let reader = Arc::new(RecordingReader::default());
    let oauth = "sk-ant-oat-managed";
    *reader.answers.lock().unwrap() = BTreeMap::from([
        ("ANTHROPIC_API_KEY".to_owned(), oauth.to_owned()),
        ("ANTHROPIC_API_BASE".to_owned(), "https://vault".to_owned()),
    ]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let target = LiveAnthropicTarget {
        secrets: &secrets,
        use_bearer_for_custom_base: false,
    };
    let explicit = key.map(SecretString::from);
    let input = TargetCall {
        model: "claude-sonnet-4-5",
        provider: "anthropic",
        headers: header
            .into_iter()
            .map(|name| (name.to_owned(), "sent".to_owned()))
            .collect(),
        optional_params: &IndexMap::new(),
        messages: &[],
        api_key: explicit.as_ref(),
        api_base,
    };
    let prepared = target.prepare(input, &context(&redactor())).await.unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
    assert_eq!(prepared.url, expected_url);
    if let Some(name) = header {
        assert_eq!(prepared.headers.get(name).unwrap(), "sent");
    } else if let Some(value) = key {
        assert_eq!(prepared.headers.get("x-api-key").unwrap(), value);
    } else {
        assert_eq!(
            prepared.headers.get("authorization").unwrap(),
            "Bearer sk-ant-oat-managed"
        );
    }
}

#[tokio::test]
async fn live_target_rejects_before_url() {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let target = LiveAnthropicTarget {
        secrets: &secrets,
        use_bearer_for_custom_base: false,
    };
    let input = TargetCall {
        model: "claude-sonnet-4-5",
        provider: "anthropic",
        headers: IndexMap::new(),
        optional_params: &IndexMap::new(),
        messages: &[],
        api_key: None,
        api_base: None,
    };
    let Err(failure) = target.prepare(input, &context(&redactor())).await else {
        panic!("a credential is required");
    };
    assert_eq!(failure.status, Some(401));
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(
        *reader.reads.lock().unwrap(),
        ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
    );
}
