use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::{Either, join, select};
use rstest::rstest;
use rustls::server::Acceptor;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::LazyConfigAcceptor;
use url::Url;

use crate::api::audio_routes::calls::{AudioCallType, AudioFailure};
use crate::api::audio_routes::{AudioState, render, transcription};

use super::provider_reads::{
    AUDIO, MINIMAX, RUNWAY, assert_envelope, configured_routes, receive, runway_poll, speech_tls,
};
use super::support::{
    FakeCalls, FakeHooks, Part, SPEECH_BODY, SPEECH_CONFIG, WHISPER_CONFIG, audio_state,
    body_bytes, body_json, config_with, generic_failure, header_text, http_failure, multipart,
    post, post_json, proxy_failure, transcription_form,
};

pub(super) async fn run() {
    speech_errors_before_provider().await;
    unreadable_form().await;
    http_exceptions().await;
    error_bodies().await;
    speech_provider_failure().await;
    filename_none().await;
    empty_filename().await;
}

async fn speech_tunnel(proxy: &TcpListener, host: &str, establish: bool) -> TcpStream {
    let (mut socket, _peer) = proxy.accept().await.unwrap();
    assert!(
        receive(&mut socket)
            .await
            .starts_with(&format!("CONNECT {host}:443 "))
    );
    if establish {
        socket
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
    }
    socket
}

enum ConnectFailure {
    BeforeReply,
    Eof,
    Reset,
    Alert,
}

async fn fail_tunnel(proxy: &TcpListener, failure: ConnectFailure) {
    let establish = !matches!(failure, ConnectFailure::BeforeReply);
    let initial = speech_tunnel(proxy, "speech.test", establish).await;
    if !establish {
        return;
    }
    // Wait for the ClientHello so the failure happens after the client accepted CONNECT.
    let mut hello = LazyConfigAcceptor::new(Acceptor::default(), initial)
        .await
        .unwrap();
    match failure {
        ConnectFailure::BeforeReply | ConnectFailure::Eof => {}
        ConnectFailure::Reset => hello.io.set_zero_linger().unwrap(),
        // TLS fatal handshake_failure.
        ConnectFailure::Alert => hello
            .io
            .write_all(b"\x15\x03\x03\x00\x02\x02\x28")
            .await
            .unwrap(),
    }
}

fn proxy_routes(proxy: &TcpListener) -> AudioState {
    let address = proxy.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{MINIMAX}', api_base: 'https://speech.test', api_key: deployed, ssl_verify: false, timeout: 2}}\nlitellm_settings: {{disable_aiohttp_transport: true}}\nenvironment_variables:\n  HTTPS_PROXY: 'http://{address}'"
    );
    configured_routes(config_with(&source, &[]), None, &Arc::default(), None)
}

#[tokio::test]
async fn speech_proxy_read_reset() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let request = post_json(proxy_routes(&proxy), "/v1/audio/speech", SPEECH_BODY);
    let reset = async {
        let socket = speech_tunnel(&proxy, "speech.test", false).await;
        socket.set_zero_linger().unwrap();
    };
    let (response, ()) = timeout(Duration::from_secs(5), join(request, reset))
        .await
        .unwrap();
    timeout(Duration::from_millis(100), proxy.accept())
        .await
        .unwrap_err();
    assert_envelope(response, 500, &JsonValue::Null).await;
}

#[rstest]
#[case::before_reply(ConnectFailure::BeforeReply)]
#[case::during_tls(ConnectFailure::Eof)]
#[case::reset(ConnectFailure::Reset)]
#[case::fatal_alert(ConnectFailure::Alert)]
#[tokio::test]
async fn speech_httpx_connect_retry(#[case] failure: ConnectFailure) {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = proxy_routes(&proxy);
    let serve_proxy = async {
        fail_tunnel(&proxy, failure).await;
        let retry = speech_tunnel(&proxy, "speech.test", true).await;
        let mut tls = speech_tls(b"http/1.1").accept(retry).await.unwrap();
        assert!(receive(&mut tls).await.starts_with("POST /v1/t2a_v2 "));
        tls.write_all(&reply("200 OK", &[], AUDIO)).await.unwrap();
    };
    let request = post_json(state, "/v1/audio/speech", SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, serve_proxy))
        .await
        .unwrap();
    assert_eq!(body_bytes(response).await, b"ID3");
}

#[tokio::test]
async fn speech_tls_alert_after_post() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{MINIMAX}', api_base: 'https://{address}', api_key: deployed, ssl_verify: false, timeout: 2}}\nlitellm_settings: {{disable_aiohttp_transport: true}}"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let alert = async {
        let (socket, _peer) = listener.accept().await.unwrap();
        let mut tls = speech_tls(b"http/1.1").accept(socket).await.unwrap();
        assert!(receive(&mut tls).await.starts_with("POST /v1/t2a_v2 "));
        // An invalid record type makes rustls send an encrypted fatal decode_error alert.
        let session = tls.get_mut().1;
        let mut invalid = b"\xff\x03\x03\x00\x01\x00".as_slice();
        assert_eq!(session.read_tls(&mut invalid).unwrap(), 6);
        session.process_new_packets().unwrap_err();
        assert!(session.wants_write());
        tls.flush().await.unwrap();
    };
    let request = post_json(state, "/v1/audio/speech", SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, alert))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    // A replay would need a second TLS connection.
    timeout(Duration::from_millis(100), listener.accept())
        .await
        .unwrap_err();
}

#[rstest]
#[case::prefixed("minimax/voice-v1", "voice-v1", "model_info: {mode: audio_speech}", "")]
#[case::explicit_provider(
    "tts-1, custom_llm_provider: minimax",
    "tts-1",
    "model_info: {mode: audio_speech}",
    ""
)]
#[case::catalog("tts-1, custom_llm_provider: minimax", "tts-1", "", "")]
#[case::prefixed_catalog("minimax/tts-1", "tts-1", "", "")]
#[case::prefixed_unknown("minimax/voice-v1", "voice-v1", "", "")]
#[case::registered(
    "my-llm/my-voice, custom_llm_provider: minimax",
    "my-llm/my-voice",
    "",
    "litellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: handlers.instance}\n"
)]
#[tokio::test]
async fn custom_minimax_speech_format(
    #[case] declaration: &str,
    #[case] model: &str,
    #[case] info: &str,
    #[case] settings: &str,
) {
    let server = serve_each(vec![reply("200 OK", &[], AUDIO)]).unwrap();
    let base = server.address;
    let source = format!(
        "{settings}model_list:\n  - model_name: tts\n    {info}\n    litellm_params: {{model: {declaration}, api_base: 'http://{base}', api_key: deployed, response_format: wav}}"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let response = post_json(state, "/v1/audio/speech", SPEECH_BODY).await;
    assert_eq!(body_bytes(response).await, b"ID3");
    let calls = server.finish().unwrap();
    let payload: JsonValue = serde_json::from_str(&calls.first().unwrap().body).unwrap();
    assert_eq!(
        payload.get("model").and_then(JsonValue::as_str),
        Some(model)
    );
    assert_eq!(
        payload
            .pointer("/audio_setting/format")
            .and_then(JsonValue::as_str),
        Some("wav")
    );
}

fn speech_routes(declaration: &str, base: SocketAddr) -> AudioState {
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: {declaration}, api_base: 'http://{base}', api_key: deployed, timeout: 2}}"
    );
    configured_routes(config_with(&source, &[]), None, &Arc::default(), None)
}

#[rstest]
#[case::configured("tts-1, custom_llm_provider: runwayml", r#""alloy""#)]
#[case::plain("tts-1", "null")]
#[case::elevenlabs("elevenlabs/eleven_multilingual_v2", r#"{"id":"echo"}"#)]
#[tokio::test]
async fn speech_provider_override(#[case] declaration: &str, #[case] voice: &str) {
    let server = serve_each(vec![reply("200 OK", &[], AUDIO)]).unwrap();
    let state = speech_routes(declaration, server.address);
    let body = format!(
        r#"{{"model":"tts","input":"hello","voice":{voice},"custom_llm_provider":"minimax"}}"#
    );
    let response = post_json(state, "/v1/audio/speech", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_bytes(response).await, b"ID3");
    let requests = server.finish().unwrap();
    let submission = requests.first().unwrap();
    assert_eq!(submission.line, "POST /v1/t2a_v2 HTTP/1.1");
    assert!(submission.head.contains("authorization: Bearer deployed"));
}

#[rstest]
#[case::to_runway(MINIMAX, "", "runwayml", "api.dev.runwayml.com", "fallback")]
#[case::to_minimax(RUNWAY, "", "minimax", "api.minimax.io", "fallback")]
#[case::openai_default("tts-1", "", "minimax", "api.minimax.io", "fallback")]
#[case::plain_runway("tts-1", "", "runwayml", "api.dev.runwayml.com", "fallback")]
#[case::same_provider(MINIMAX, "", "minimax", "api.minimax.io", "deployed")]
#[case::empty_base("tts-1", "api_base: '', ", "minimax", "api.minimax.io", "fallback")]
#[tokio::test]
async fn speech_override_credentials(
    #[case] model: &str,
    #[case] base: &str,
    #[case] provider: &str,
    #[case] host: &str,
    #[case] expected: &str,
) {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = proxy.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{model}', {base}api_key: deployed, extra_headers: {{X-Private: deployed}}, ssl_verify: false, timeout: 2}}\nlitellm_settings: {{disable_aiohttp_transport: true, api_key: fallback}}\nenvironment_variables:\n  HTTPS_PROXY: 'http://{address}'"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let body = format!(r#"{{"model":"tts","input":"hello","custom_llm_provider":"{provider}"}}"#);
    let upstream = async {
        let socket = speech_tunnel(&proxy, host, true).await;
        let mut tls = speech_tls(b"http/1.1").accept(socket).await.unwrap();
        let sent = receive(&mut tls).await;
        assert!(sent.starts_with("POST "));
        assert!(sent.contains(&format!("authorization: Bearer {expected}\r\n")));
        if expected == "deployed" {
            assert!(sent.contains("x-private: deployed"));
        } else {
            assert!(!sent.contains("deployed"));
        }
        tls.write_all(&reply("400 Bad Request", &[], "{}"))
            .await
            .unwrap();
    };
    let request = post_json(state, "/v1/audio/speech", &body);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, upstream))
        .await
        .unwrap();
    assert!(!response.status().is_success());
}

#[tokio::test]
async fn speech_override_default_poll() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = proxy.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: tts-1, api_key: deployed, timeout: 2}}\nlitellm_settings: {{disable_aiohttp_transport: true, ssl_verify: false, api_key: fallback}}\nenvironment_variables:\n  HTTPS_PROXY: 'http://{address}'"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let body = r#"{"model":"tts","input":"hello","custom_llm_provider":"runwayml"}"#;
    let upstream = async {
        let host = "api.dev.runwayml.com";
        let submit_socket = speech_tunnel(&proxy, host, true).await;
        let mut submit = speech_tls(b"http/1.1").accept(submit_socket).await.unwrap();
        let sent = receive(&mut submit).await;
        assert!(sent.starts_with("POST /v1/text_to_speech "));
        assert!(sent.contains("authorization: Bearer fallback\r\n"));
        submit
            .write_all(&reply("200 OK", &[], r#"{"id":"job"}"#))
            .await
            .unwrap();
        let poll_socket = speech_tunnel(&proxy, host, true).await;
        let mut poll = speech_tls(b"http/1.1").accept(poll_socket).await.unwrap();
        let polled = receive(&mut poll).await;
        assert!(polled.starts_with("GET /v1/tasks/job "));
        assert!(polled.contains("authorization: Bearer fallback\r\n"));
        poll.write_all(&reply(
            "200 OK",
            &[],
            r#"{"status":"FAILED","failure":"test"}"#,
        ))
        .await
        .unwrap();
    };
    let request = post_json(state, "/v1/audio/speech", body);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, upstream))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn speech_override_shared_poll() {
    let created = reply("200 OK", &[], r#"{"id":"job"}"#);
    let audio = serve_each(vec![reply("200 OK", &[], "ID3")]).unwrap();
    let address = audio.address;
    let done = format!(r#"{{"status":"SUCCEEDED","output":["http://{address}/audio"]}}"#);
    let server = serve_each(vec![created, reply("200 OK", &[], &done)]).unwrap();
    let base = server.address;
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{MINIMAX}', api_base: 'http://{base}/shared', api_key: deployed, timeout: 2}}\nenvironment_variables:\n  HTTPS_PROXY: 'http://{base}'"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let body = r#"{"model":"tts","input":"hello","custom_llm_provider":"runwayml"}"#;
    let response = post_json(state, "/v1/audio/speech", body).await;
    assert_eq!(body_bytes(response).await, b"ID3");
    let downloads = audio.finish().unwrap();
    assert!(!downloads.first().unwrap().head.contains("authorization:"));
    let calls = server.finish().unwrap();
    assert_eq!(
        calls.first().unwrap().line,
        "POST /shared/v1/text_to_speech HTTP/1.1"
    );
    let poll = calls.last().unwrap();
    assert_eq!(poll.line, "GET /shared/v1/tasks/job HTTP/1.1");
    assert!(poll.head.contains("authorization: Bearer deployed"));
}

#[rstest]
#[case::catalog(
    "tts-1, custom_llm_provider: minimax",
    JsonValue::from("internal_server_error")
)]
#[case::prefixed("minimax/tts-1", JsonValue::Null)]
#[tokio::test]
async fn speech_minimax_refusal(#[case] declaration: &str, #[case] kind: JsonValue) {
    let refused = RefusedPort::bind().unwrap();
    let state = speech_routes(declaration, refused.address);
    let response = post_json(state, "/v1/audio/speech", SPEECH_BODY).await;
    assert_envelope(response, 500, &kind).await;
}

#[tokio::test]
async fn speech_minimax_error_uses_initial_provider() {
    let server = serve_each(vec![reply("200 OK", &[], r#"{"status":2}"#)]).unwrap();
    let state = speech_routes("tts-1, custom_llm_provider: minimax", server.address);
    let response = post_json(state, "/v1/audio/speech", SPEECH_BODY).await;
    assert_envelope(response, 200, &JsonValue::Null).await;
    let requests = server.finish().unwrap();
    assert_eq!(requests.first().unwrap().line, "POST /v1/t2a_v2 HTTP/1.1");
}

#[rstest]
#[case::minimax("speech-02-hd", "minimax")]
#[case::runway("eleven_multilingual_v2", "runwayml")]
#[case::rate_limit_in_name("rate-limited-voice", "runwayml")]
#[tokio::test]
async fn speech_bare_model_lookup(#[case] model: &str, #[case] provider: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = listener.local_addr().unwrap();
    let state = speech_routes(&format!("{model}, custom_llm_provider: {provider}"), base);
    let response = post_json(state, "/v1/audio/speech", SPEECH_BODY).await;
    timeout(Duration::from_millis(100), listener.accept())
        .await
        .unwrap_err();
    assert_envelope(response, 400, &JsonValue::Null).await;
}

#[tokio::test]
async fn speech_bare_model_uses_known_base() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = proxy.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: voice-v1, custom_llm_provider: minimax, api_base: 'https://api.mistral.ai/v1', api_key: deployed, ssl_verify: false, timeout: 2}}\nlitellm_settings: {{disable_aiohttp_transport: true}}\nenvironment_variables:\n  HTTPS_PROXY: 'http://{address}'"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let upstream = async {
        let socket = speech_tunnel(&proxy, "api.mistral.ai", true).await;
        let mut tls = speech_tls(b"http/1.1").accept(socket).await.unwrap();
        assert!(receive(&mut tls).await.starts_with("POST "));
        tls.write_all(&reply("200 OK", &[], AUDIO)).await.unwrap();
    };
    let request = post_json(state, "/v1/audio/speech", SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, upstream))
        .await
        .unwrap();
    assert_eq!(body_bytes(response).await, b"ID3");
}

#[rstest]
#[case::text("wav", false)]
#[case::object("{type: json_object}", true)]
#[test]
fn chat_deployment_response_format(#[case] format: &str, #[case] chat_object: bool) {
    let source = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, response_format: {format}}}"
    );
    let config = config_with(&source, &[]);
    let params = &config.sections.deployment_request_params.deployments;
    assert_eq!(
        params.first().unwrap().response_format.is_some(),
        chat_object
    );
}

#[rstest]
#[case::lowercase_first(
    r#"{"x-runway-version":"2029-01-01","X-Runway-Version":"2028-04-04"}"#,
    ["2029-01-01", "2028-04-04"]
)]
#[case::canonical_first(
    r#"{"X-Runway-Version":"2028-04-04","x-runway-version":"2029-01-01"}"#,
    ["2028-04-04", "2029-01-01"]
)]
#[case::lowercase_only(
    r#"{"x-runway-version":"2029-01-01, 2028-04-04"}"#,
    ["2029-01-01, 2028-04-04", "2024-11-06"]
)]
#[tokio::test]
async fn speech_httpx_runway_versions(#[case] headers: &str, #[case] expected: [&str; 2]) {
    let task = reply("200 OK", &[], r#"{"id":"job"}"#);
    let server = serve_each(vec![task]).unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = proxy.local_addr().unwrap();
    let target = server.address;
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{RUNWAY}', api_base: 'http://{target}', api_key: deployed, timeout: 2}}\nlitellm_settings: {{disable_aiohttp_transport: true, ssl_verify: false}}\nenvironment_variables:\n  HTTPS_PROXY: 'http://{address}'\n  NO_PROXY: '127.0.0.1'"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let request_body = format!(r#"{{"model":"tts","input":"hello","extra_headers":{headers}}}"#);
    let poll_version = expected.join(", ");
    let poll = async {
        let mut connection = runway_poll(&proxy, &poll_version).await;
        let body = r#"{"status":"FAILED","failure":"No deployments available"}"#;
        connection
            .write_all(&reply("200 OK", &[], body))
            .await
            .unwrap();
    };
    let request = post_json(state, "/v1/audio/speech", &request_body);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, poll))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let calls = server.finish().unwrap();
    let versions: Vec<_> = calls[0]
        .head
        .lines()
        .filter_map(|line| line.strip_prefix("x-runway-version: "))
        .collect();
    assert_eq!(versions, expected);
}

#[rstest]
#[case::dot(".example.test", "https://example.test", false)]
#[case::suffix("example.test", "https://api.example.test", false)]
#[case::star("*", "https://speech.test", false)]
#[case::different_host("example.test", "https://other.test", true)]
#[case::empty_entry(", unrelated.test", "https://example.test.", true)]
#[test]
fn speech_proxy_host_matching(#[case] bypass: &str, #[case] target: &str, #[case] proxied: bool) {
    let environment = BTreeMap::from([
        (
            String::from("HTTPS_PROXY"),
            String::from("http://127.0.0.1:8080"),
        ),
        (String::from("NO_PROXY"), bypass.to_owned()),
    ]);
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap();
    assert_eq!(
        policy.route(&Url::parse(target).unwrap()).is_some(),
        proxied
    );
}

struct SpeechBodyCase {
    raw: &'static [u8],
    status: StatusCode,
    message: Option<&'static str>,
    error_type: &'static str,
    param: &'static str,
    code: &'static str,
}

const SPEECH_BODY_CASES: [SpeechBodyCase; 6] = [
    SpeechBodyCase {
        raw: b"\"not-an-object\"",
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: None,
        error_type: "None",
        param: "None",
        code: "500",
    },
    SpeechBodyCase {
        raw: br#"{"input":"hello","voice":"alloy"}"#,
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: None,
        error_type: "None",
        param: "None",
        code: "500",
    },
    SpeechBodyCase {
        raw: b"",
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: None,
        error_type: "None",
        param: "None",
        code: "500",
    },
    SpeechBodyCase {
        raw: b"{\"model\": \"\xff\"}",
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: None,
        error_type: "None",
        param: "None",
        code: "500",
    },
    SpeechBodyCase {
        raw: b"{\"model\":",
        status: StatusCode::BAD_REQUEST,
        message: Some("the request body is not valid JSON"),
        error_type: "invalid_request_error",
        param: "request_body",
        code: "400",
    },
    SpeechBodyCase {
        raw: b"not json at all",
        status: StatusCode::BAD_REQUEST,
        message: Some("the request body is not valid JSON"),
        error_type: "invalid_request_error",
        param: "request_body",
        code: "400",
    },
];

// decoded JSON failures answer the shared request-body 400, while empty, non-UTF-8 and non-object bodies keep the generic 500
async fn speech_errors_before_provider() {
    for case in &SPEECH_BODY_CASES {
        let calls = FakeCalls::new();
        let config = config_with(SPEECH_CONFIG, &[]);
        let response = post(
            audio_state(&config, None, &calls, None),
            "/v1/audio/speech",
            &[("content-type", "application/json")],
            None,
            Body::from(case.raw),
        )
        .await;
        assert_eq!(response.status(), case.status);
        assert_eq!(calls.speech_count(), 0);
        let body = body_json(response).await;
        if let Some(message) = case.message {
            assert_eq!(
                body.pointer("/error/message").and_then(JsonValue::as_str),
                Some(message)
            );
        }
        assert_eq!(
            body.pointer("/error/type").and_then(JsonValue::as_str),
            Some(case.error_type)
        );
        assert_eq!(
            body.pointer("/error/param").and_then(JsonValue::as_str),
            Some(case.param)
        );
        assert_eq!(
            body.pointer("/error/code").and_then(JsonValue::as_str),
            Some(case.code)
        );
    }
}

// a multipart form too broken to parse is a 400 from the form decoder, never a provider call
async fn unreadable_form() {
    let calls = FakeCalls::new();
    let config = config_with(WHISPER_CONFIG, &[]);
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", "multipart/form-data; boundary=b083")],
        None,
        Body::from("not a multipart body"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(calls.transcription_count(), 0);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("400")
    );
}

// the pre-call hook fails on the route the call type names, with the trusted call id on the answer
async fn failure_response(call_type: AudioCallType, failure: AudioFailure) -> Response {
    let calls = FakeCalls::new();
    let hooks = FakeHooks::new();
    hooks.fail_pre_call(failure);
    let form = transcription_form("whisper");
    let (config, uri, content_type, body) = match call_type {
        AudioCallType::Speech => (
            config_with(SPEECH_CONFIG, &[]),
            "/v1/audio/speech",
            String::from("application/json"),
            Body::from(SPEECH_BODY),
        ),
        AudioCallType::Transcription => (
            config_with(WHISPER_CONFIG, &[]),
            "/v1/audio/transcriptions",
            form.0.clone(),
            Body::from(form.1),
        ),
    };
    post(
        audio_state(&config, None, &calls, Some(&hooks)),
        uri,
        &[
            ("content-type", content_type.as_str()),
            ("x-litellm-call-id", "call-audio"),
        ],
        None,
        body,
    )
    .await
}

async fn http_exceptions() {
    speech_http_exception().await;
    transcription_http_exception().await;
}

async fn speech_http_exception() {
    let response = failure_response(
        AudioCallType::Speech,
        http_failure(418, "blocked", &[("x-kept", "kept")]),
    )
    .await;
    assert_eq!(response.status(), StatusCode::from_u16(418).expect("418"));
    assert_eq!(header_text(&response, "x-kept"), Some(String::from("kept")));
    assert_eq!(
        header_text(&response, "x-litellm-call-id"),
        Some(String::from("call-audio"))
    );
    let body = body_json(response).await;
    let expected: JsonValue = serde_json::from_str(r#"{"detail":"blocked"}"#).expect("the detail");
    assert_eq!(body, expected);
}

async fn transcription_http_exception() {
    let response = failure_response(
        AudioCallType::Transcription,
        http_failure(418, "blocked", &[("x-kept", "kept")]),
    )
    .await;
    assert_eq!(response.status(), StatusCode::from_u16(418).expect("418"));
    assert_eq!(header_text(&response, "x-kept"), None);
    assert_eq!(
        header_text(&response, "x-litellm-call-id"),
        Some(String::from("call-audio"))
    );
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/message").and_then(JsonValue::as_str),
        Some("blocked")
    );
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("418")
    );
}

fn permission_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("blocked"),
        error_type: String::from("permission_error"),
        param: None,
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// speech keeps the exception's code; transcription re-wraps it through the generic branch at 500
async fn error_bodies() {
    for (call_type, status, code) in [
        (AudioCallType::Speech, StatusCode::FORBIDDEN, "403"),
        (
            AudioCallType::Transcription,
            StatusCode::INTERNAL_SERVER_ERROR,
            "500",
        ),
    ] {
        assert_proxy_error(call_type, status, code).await;
        assert_generic_error(call_type).await;
    }
}

async fn assert_proxy_error(call_type: AudioCallType, status: StatusCode, code: &str) {
    let response = failure_response(call_type, proxy_failure(permission_exception())).await;
    assert_eq!(response.status(), status);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/message").and_then(JsonValue::as_str),
        Some("blocked")
    );
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("permission_error")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some(code)
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
}

async fn assert_generic_error(call_type: AudioCallType) {
    let response = failure_response(call_type, generic_failure("boom")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("500")
    );
}

// a provider failure ends the speech request through the generic branch, after the provider call
async fn speech_provider_failure() {
    let calls = FakeCalls::new();
    calls.speech_failure(generic_failure("boom"));
    let config = config_with(SPEECH_CONFIG, &[]);
    let response = post_json(
        audio_state(&config, None, &calls, None),
        "/v1/audio/speech",
        SPEECH_BODY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(calls.speech_count(), 1);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("None")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("500")
    );
}

async fn filename_none() {
    let failure = transcription::filename_check(None).expect_err("a missing filename is refused");
    let response = render::failure(AudioCallType::Transcription, failure, "call-none", false);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/message").and_then(JsonValue::as_str),
        Some("File name is None. Please check your file name")
    );
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("bad_request")
    );
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("file")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("500")
    );
    transcription::filename_check(Some("")).expect("an empty filename is not None");
}

async fn empty_filename() {
    let calls = FakeCalls::new();
    let config = config_with(WHISPER_CONFIG, &[]);
    let form = multipart(&[
        Part {
            name: "file",
            filename: Some(""),
            content_type: Some("audio/wav"),
            value: b"RIFF-wav",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"whisper",
        },
    ]);
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(calls.last_transcription().filename, "");
}

#[rstest]
#[case::voice(r#"{"model":"tts","input":"hello","voice":true}"#, "voice")]
#[case::key(r#"{"model":"tts","input":"hello","api_key":7}"#, "api_key")]
#[case::headers(
    r#"{"model":"tts","input":"hello","extra_headers":{"x-test":7}}"#,
    "extra_headers"
)]
#[tokio::test]
async fn speech_invalid_field(#[case] request: &str, #[case] field: &str) {
    let calls = FakeCalls::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let state = audio_state(&config, None, &calls, None);
    let response = post_json(state, "/v1/audio/speech", request).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(calls.speech_count(), 0);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some(field)
    );
}

#[rstest]
#[case::count(1024, 0, StatusCode::OK)]
#[case::extra_name(1025, 0, StatusCode::BAD_REQUEST)]
#[case::map_overflow(0x8001, 0, StatusCode::BAD_REQUEST)]
#[case::bytes(1, 0xEFFE, StatusCode::OK)]
#[case::extra_byte(1, 0xEFFF, StatusCode::BAD_REQUEST)]
#[case::aggregate(2, 0x77FF, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn speech_header_limits(
    #[case] count: usize,
    #[case] length: usize,
    #[case] status: StatusCode,
) {
    let calls = FakeCalls::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let state = audio_state(&config, None, &calls, None);
    let headers: BTreeMap<_, _> = (0..count)
        .map(|index| (format!("x{index}"), "v".repeat(length)))
        .collect();
    let fields = serde_json::to_string(&headers).unwrap();
    let body = format!(r#"{{"model":"tts","input":"a","voice":"alloy","extra_headers":{fields}}}"#);
    let response = post_json(state, "/v1/audio/speech", &body).await;
    assert_eq!(response.status(), status);
    assert_eq!(calls.speech_count(), usize::from(status.is_success()));
    if status.is_client_error() {
        let error = body_json(response).await;
        assert_eq!(
            error.pointer("/error/param").and_then(JsonValue::as_str),
            Some("extra_headers")
        );
    }
}

#[rstest]
#[case::absent("", false)]
#[case::null(r#","extra_headers":null"#, false)]
#[case::empty(r#","extra_headers":{}"#, true)]
#[case::provided(r#","extra_headers":{"X-Provider":"caller"}"#, true)]
#[tokio::test]
async fn speech_header_presence(#[case] fields: &str, #[case] supplied: bool) {
    let calls = FakeCalls::new();
    let config = config_with(SPEECH_CONFIG, &[]);
    let state = audio_state(&config, None, &calls, None);
    let body = format!(r#"{{"model":"tts","input":"a","voice":"alloy"{fields}}}"#);
    let response = post_json(state, "/v1/audio/speech", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(calls.last_speech().headers_supplied, supplied);
}

#[rstest]
#[case::poll_scheme(
    "https://api.dev.runwayml.com",
    "https://api.dev.runwayml.com/v1/tasks/job",
    false
)]
#[case::other_scheme(
    "https://api.dev.runwayml.com",
    "http://api.dev.runwayml.com/v1/tasks/job",
    true
)]
#[case::matching_port("speech.test:8443", "https://speech.test:8443/submit", false)]
#[case::other_port("speech.test:8443", "https://speech.test:8444/submit", true)]
#[case::hostless_port("https://:8443", "https://speech.test:8443/submit", false)]
#[case::different_port("https://:8443", "https://speech.test:8444/submit", true)]
#[case::different_scheme("https://:8443", "http://speech.test:8443/submit", true)]
#[case::exact_host(".example.test", "https://example.test", true)]
#[case::subdomain(".example.test", "https://speech.example.test", false)]
#[case::unrelated(".example.test", "https://other.test", true)]
#[case::wildcard("other.test, *, unrelated.test", "https://speech.test", false)]
#[case::domain("example.test", "https://example.test", false)]
#[case::subdomain_without_dot("example.test", "https://speech.example.test", false)]
#[case::domain_boundary("example.test", "https://otherexample.test", true)]
#[case::any_https("https://", "https://speech.test", false)]
#[case::wrong_scheme("https://", "http://speech.test", true)]
#[case::any_scheme("all://", "https://speech.test", false)]
#[case::localhost("localhost", "https://localhost", false)]
#[case::localhost_subdomain("localhost", "https://speech.localhost", true)]
#[case::ipv4("127.0.0.1", "http://127.0.0.1:8081", false)]
#[case::ipv6("::1", "http://[::1]:8081", false)]
#[case::different_ip("::1", "http://[::2]:8081", true)]
#[case::empty("", "https://speech.test", true)]
#[test]
fn speech_httpx_proxy_url_matching(
    #[case] bypass: &str,
    #[case] target: &str,
    #[case] proxied: bool,
) {
    assert_httpx_route("ALL_PROXY", bypass, target, proxied);
}

#[rstest]
#[case::scheme_mount("HTTPS_PROXY", "all://", true)]
#[case::all_mount("ALL_PROXY", "all://", false)]
#[case::same_scheme("HTTPS_PROXY", "https://", false)]
#[case::hostless_path("ALL_PROXY", "https:///", false)]
#[case::hostless_tie("HTTPS_PROXY", "https:///", true)]
#[case::hostless_query("ALL_PROXY", "https://?q", false)]
#[case::hostless_fragment("ALL_PROXY", "https://#fragment", false)]
#[case::same_priority("ALL_PROXY", "all://*", true)]
#[case::scheme_beats_all("ALL_PROXY", "https://*", false)]
#[case::host_mount("HTTPS_PROXY", "runwayml.com", false)]
#[case::port_mount("HTTPS_PROXY", "https://:8443", false)]
#[test]
fn speech_httpx_mount_priority(#[case] name: &str, #[case] bypass: &str, #[case] proxied: bool) {
    let poll = "https://api.dev.runwayml.com:8443/v1/tasks/job";
    assert_httpx_route(name, bypass, poll, proxied);
}

fn assert_httpx_route(name: &str, bypass: &str, target: &str, proxied: bool) {
    let environment = BTreeMap::from([
        (name.to_owned(), String::from("http://127.0.0.1:8080")),
        (String::from("NO_PROXY"), bypass.to_owned()),
    ]);
    let policy = resolve_httpx(&environment);
    assert_eq!(
        policy.route(&Url::parse(target).unwrap()).is_some(),
        proxied
    );
}

#[rstest]
#[case::matching(true)]
#[case::nonmatching(false)]
#[tokio::test]
async fn speech_httpx_submission_proxy_port(#[case] matching: bool) {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = provider.local_addr().unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    let exclusion = if matching { target } else { proxy_address };
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{MINIMAX}', api_base: 'http://{target}', api_key: deployed, timeout: 2}}\nlitellm_settings: {{disable_aiohttp_transport: true}}\nenvironment_variables:\n  HTTP_PROXY: 'http://{proxy_address}'\n  NO_PROXY: 'http://{exclusion}'"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let upstream = async {
        let (accepted, direct) =
            match select(Box::pin(provider.accept()), Box::pin(proxy.accept())).await {
                Either::Left((accepted, _pending)) => (accepted, true),
                Either::Right((accepted, _pending)) => (accepted, false),
            };
        assert_eq!(direct, matching);
        let (mut socket, _peer) = accepted.unwrap();
        assert!(receive(&mut socket).await.starts_with("POST "));
        socket
            .write_all(&reply("200 OK", &[], AUDIO))
            .await
            .unwrap();
    };
    let request = post_json(state, "/v1/audio/speech", SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, upstream))
        .await
        .unwrap();
    assert_eq!(body_bytes(response).await, b"ID3");
}
