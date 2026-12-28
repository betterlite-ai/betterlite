use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::reply::reply;
use futures_util::future::join;
use rstest::rstest;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio::time::timeout;
use url::Url;

use crate::api::audio_routes::calls::{AudioCallType, AudioFailure};
use crate::api::audio_routes::{render, transcription};

use super::provider_reads::{AUDIO, MINIMAX, configured_routes, receive, speech_tls};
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

#[tokio::test]
async fn speech_httpx_connect_eof() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = proxy.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{MINIMAX}', api_base: 'https://speech.test', api_key: deployed, ssl_verify: false, timeout: 2}}\nlitellm_settings: {{disable_aiohttp_transport: true}}\nenvironment_variables:\n  HTTPS_PROXY: 'http://{address}'"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let serve_proxy = async {
        let (mut initial, _peer) = proxy.accept().await.unwrap();
        assert!(
            receive(&mut initial)
                .await
                .starts_with("CONNECT speech.test:443 ")
        );
        drop(initial);
        let (mut retry, _remote) = proxy.accept().await.unwrap();
        assert!(
            receive(&mut retry)
                .await
                .starts_with("CONNECT speech.test:443 ")
        );
        retry
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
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

#[rstest]
#[case::openai_chat("openai/gpt-4o")]
#[case::minimax_chat("minimax/MiniMax-M2")]
#[test]
fn chat_deployment_rejects_audio_format(#[case] model: &str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let source = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: '{model}', response_format: wav}}"
    );
    let Err(ConfigError::InvalidScalar { path, .. }) = loader.load(&source) else {
        panic!("chat deployment response formats must be objects");
    };
    assert_eq!(path, "model_list.0.litellm_params.response_format");
}

#[rstest]
#[case::exact_host("all://*.example.test", "https://example.test", true)]
#[case::subdomain("all://*.example.test", "https://speech.example.test", false)]
#[case::unrelated("all://*.example.test", "https://other.test", true)]
#[case::legacy_dot(".example.test", "https://example.test", false)]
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
