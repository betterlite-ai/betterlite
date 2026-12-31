#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::{Config, GeneralSettings, LiteLlmParams, ProxyTrust};
use betterlite_core::api::deepgram::transcription::request::API_KEY_VARIABLE;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::{Either, join, select};
use h2::Reason;
use h2::server::handshake;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};
use tokio_rustls::server::TlsStream;

use super::provider_fixture::BoundProvider;
use super::support::{
    BodyPreparation, FakeHooks, NoHooks, SPEECH_BODY, body_bytes, body_json, config_with, post,
    post_json, receive, speech_tls, transcription_form,
};
use crate::api::audio_routes::AudioState;
use crate::api::audio_routes::calls::AudioFailure;
use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::production::upstream::{Upstream, serve};
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::vertex_embedding::tests::test_vertex_mint;
use crate::server::shared_state::shared;
use crate::state::ServerState;

fn audio_routes(base: &str, model: &str, key: &str, reader: &Arc<RecordingReader>) -> AudioState {
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{model}', api_base: '{base}', timeout: 5}}\n"
    );
    configured_routes(config_with(&source, &[]), Some(key), reader, None)
}

pub(super) fn configured_routes(
    config: Config,
    key: Option<&str>,
    reader: &Arc<RecordingReader>,
    first_client: Option<ProxiedClient>,
) -> AudioState {
    let environment = config
        .environment_variables
        .iter()
        .filter_map(|(name, value)| {
            Some((name.clone(), value.as_ref()?.expose_secret().to_owned()))
        })
        .collect();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    production_routes(config, key, reader, first_client, (executor, environment))
}

fn production_routes(
    config: Config,
    key: Option<&str>,
    reader: &Arc<RecordingReader>,
    first_client: Option<ProxiedClient>,
    resources: (ChatExecutor, BTreeMap<String, String>),
) -> AudioState {
    let (executor, environment) = resources;
    let mut client = executor.client.clone();
    if let Some(initial) = first_client {
        let id = executor.deployments.first().unwrap().model_id.clone();
        client.deployments = Arc::new(BTreeMap::from([(id, initial)]));
    }
    let mut local = environment.clone();
    let mut dependencies = shared(Arc::clone(&executor.model_cost), client, environment).unwrap();
    if let Some(name) = key {
        local.insert(name.to_owned(), String::from("shadowed"));
    }
    dependencies.live_secrets = live_with_reader(
        Arc::clone(reader),
        key.map(|name| vec![name.to_owned()]),
        Arc::new(AsyncMutex::new(local)),
    );
    dependencies.secrets = Arc::clone(&dependencies.live_secrets.lookup);
    let server = ServerState::new(&config, Arc::new(executor), Arc::new(dependencies));
    AudioState {
        config: Arc::new(config),
        user_model: None,
        calls: Arc::new(ProductionCalls {
            executor: Arc::new(BoundProvider(server)),
            vertex_mint: test_vertex_mint(),
            cache: Arc::default(),
        }),
        preparation: Arc::new(BodyPreparation),
        hooks: Arc::new(NoHooks),
        upload_closes: Arc::default(),
    }
}

fn refused_provider(port: u16) -> (TcpSocket, ProxiedClient) {
    // The URL fixes the port. Only the first client resolves localhost to this non-listening socket.
    let address = SocketAddr::from(([127, 0, 0, 2], port));
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(address).unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let builder = base_builder().resolve("localhost", address);
    let client = ProxiedClient::build(builder, &Arc::new(policy), submission_limits()).unwrap();
    (socket, client)
}

#[tokio::test]
async fn provider_reads_rotated_speech() {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body: "audio",
        media: "audio/mpeg",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let key = LiteLlmParams::API_KEY_VAR;
    let reader = Arc::new(RecordingReader::default());
    let state = audio_routes(&base, "elevenlabs/eleven_multilingual_v2", key, &reader);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(key.to_owned(), String::from("first"));
    let first = post_json(state.clone(), "/v1/audio/speech", SPEECH_BODY).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(body_bytes(first).await, b"audio");
    reader
        .answers
        .lock()
        .unwrap()
        .insert(key.to_owned(), String::from("rotated"));
    let second = post_json(state, "/v1/audio/speech", SPEECH_BODY).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(body_bytes(second).await, b"audio");
    server.shutdown().await;
    let calls = upstream.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls.first().unwrap().headers.get("xi-api-key").unwrap(),
        "first"
    );
    assert_eq!(
        calls.last().unwrap().headers.get("xi-api-key").unwrap(),
        "rotated"
    );
    assert_eq!(*reader.reads.lock().unwrap(), [key, key]);
}

#[rstest]
#[case::deepgram("deepgram/nova-2", API_KEY_VARIABLE, "/listen", "Token managed",
    r#"{"metadata":{"duration":1},"results":{"channels":[{"alternatives":[{"transcript":"hello","confidence":0.9}]}]}}"#)]
#[case::soniox(
    "soniox/soniox",
    GeneralSettings::API_KEY_VAR,
    "/v1/files",
    "Bearer managed",
    r#"{"tokens":[{"text":"hello"}]}"#
)]
#[case::elevenlabs(
    "elevenlabs/scribe_v1",
    LiteLlmParams::API_KEY_VAR,
    "/v1/speech-to-text",
    "managed",
    r#"{"text":"hello"}"#
)]
#[tokio::test]
async fn provider_reads_transcription(
    #[case] model: &str,
    #[case] key: &str,
    #[case] path: &str,
    #[case] expected: &str,
    #[case] body: &'static str,
) {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body,
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(key.to_owned(), String::from("managed"));
    let state = audio_routes(&base, model, key, &reader);
    let (content_type, payload) = transcription_form("tts");
    let response = post(
        state,
        "/v1/audio/transcriptions",
        &[("content-type", &content_type)],
        None,
        Body::from(payload),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    server.shutdown().await;
    let calls = upstream.calls.lock().unwrap();
    let upload = calls.first().unwrap();
    assert_eq!(upload.path, path);
    let header = if model.starts_with("elevenlabs/") {
        "xi-api-key"
    } else {
        "authorization"
    };
    assert_eq!(upload.headers.get(header).unwrap(), expected);
    assert_eq!(*reader.reads.lock().unwrap(), [key]);
}

pub(super) const MINIMAX: &str = "minimax/speech-02-hd";
pub(super) const RUNWAY: &str = "runwayml/eleven_multilingual_v2";
const SPEECH: &str = "/v1/audio/speech";
pub(super) const AUDIO: &str = r#"{"status":0,"data":{"audio":"494433"}}"#;

#[rstest]
#[case::minimax("minimax", "MINIMAX_API_KEY")]
#[case::runway("runwayml", "RUNWAYML_API_SECRET")]
#[tokio::test]
async fn speech_override_target_key(#[case] provider: &str, #[case] key: &str) {
    let server = serve_each(vec![reply("400 Bad Request", &[], "{}")]).unwrap();
    let base = server.address;
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: tts-1, api_base: 'http://{base}', timeout: 2}}\nenvironment_variables:\n  {key}: target"
    );
    let config = config_with(&source, &[("OPENAI_API_KEY", "original")]);
    let reader = Arc::new(RecordingReader::default());
    let state = configured_routes(config, None, &reader, None);
    let body = format!(r#"{{"model":"tts","input":"hello","custom_llm_provider":"{provider}"}}"#);
    let response = post_json(state, SPEECH, &body).await;
    assert!(!response.status().is_success());
    assert_eq!(*reader.reads.lock().unwrap(), [key]);
    let calls = server.finish().unwrap();
    let sent = &calls.first().unwrap().head;
    assert!(sent.contains("authorization: Bearer target\r\n"));
    assert!(!sent.contains("original"));
}

fn speech_config(base: &str, model: &str) -> Config {
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{model}', api_base: '{base}', api_key: deployed, timeout: 1}}\n"
    );
    config_with(&source, &[])
}

#[rstest]
#[case::minimax_object(
    MINIMAX,
    r#", "voice":{"voice_id":"","id":"echo"}"#,
    "male-qn-jingying"
)]
#[case::minimax_default(MINIMAX, "", "male-qn-qingse")]
#[case::runway_object(
    RUNWAY,
    r#", "voice":{"type":"runway-preset","presetId":"James"}"#,
    "James"
)]
#[case::runway_default(RUNWAY, "", "Bernard")]
#[tokio::test]
async fn speech_prepared_options(#[case] model: &str, #[case] voice: &str, #[case] expected: &str) {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body: if model == MINIMAX { AUDIO } else { "invalid" },
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = Arc::new(RecordingReader::default());
    let state = configured_routes(speech_config(&base, model), None, &reader, None);
    let request = format!(
        r#"{{"model":"tts","input":"hello","api_key":"caller","extra_headers":{{"X-Provider":"custom"}}{voice}}}"#
    );
    let response = post_json(state, SPEECH, &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let pointer = if model == MINIMAX {
        assert_eq!(body_bytes(response).await, b"ID3");
        "/voice_setting/voice_id"
    } else {
        assert_envelope(response, 200, &JsonValue::Null).await;
        "/voice/presetId"
    };
    server.shutdown().await;
    assert!(reader.reads.lock().unwrap().is_empty());
    let calls = upstream.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let call = calls.first().unwrap();
    assert_eq!(call.headers["authorization"], "Bearer caller");
    assert_eq!(call.headers["x-provider"], "custom");
    let payload: JsonValue = serde_json::from_slice(&call.body).unwrap();
    assert_eq!(
        payload.pointer(pointer).and_then(JsonValue::as_str),
        Some(expected)
    );
}

pub(super) async fn assert_envelope(response: Response, status: u16, kind: &JsonValue) {
    assert_eq!(response.status().as_u16(), status);
    let body = body_json(response).await;
    assert_eq!(body.pointer("/error/type"), Some(kind), "{body:?}");
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some(status.to_string().as_str())
    );
}

#[tokio::test]
async fn speech_reconnects() {
    let server = serve_each(vec![reply("200 OK", &[], AUDIO)]).unwrap();
    let port = server.address.port();
    let (_socket, initial) = refused_provider(port);
    let base = format!("http://localhost:{port}");
    let state = configured_routes(
        speech_config(&base, MINIMAX),
        None,
        &Arc::default(),
        Some(initial),
    );
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    let sent = server.finish().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].head.contains("authorization: Bearer deployed"));
    assert_eq!(body_bytes(response).await, b"ID3");
}

#[rstest]
#[case::minimax(MINIMAX, JsonValue::Null)]
#[case::runway(RUNWAY, JsonValue::from("internal_server_error"))]
#[tokio::test]
async fn speech_proxy_refusal(#[case] model: &str, #[case] kind: JsonValue) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let refused = RefusedPort::bind().unwrap();
    let environment = BTreeMap::from([(String::from("HTTP_PROXY"), refused.address.to_string())]);
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap();
    let proxied =
        ProxiedClient::build(base_builder(), &Arc::new(policy), submission_limits()).unwrap();
    let state = configured_routes(
        speech_config(&base, model),
        None,
        &Arc::default(),
        Some(proxied),
    );
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_envelope(response, 500, &kind).await;
    // A fresh client would have reached this provider directly.
    timeout(Duration::from_millis(100), listener.accept())
        .await
        .unwrap_err();
}

#[tokio::test]
async fn speech_connection_exhausted() {
    let refused = RefusedPort::bind().unwrap();
    let base = format!("http://{}", refused.address);
    let state = configured_routes(speech_config(&base, RUNWAY), None, &Arc::default(), None);
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_envelope(response, 500, &JsonValue::from("internal_server_error")).await;
}

#[rstest]
#[case::minimax(MINIMAX, false, 1, "timeout", None)]
#[case::runway(RUNWAY, false, 1, "timeout", None)]
#[case::minimax_body(MINIMAX, true, 1, "timeout", None)]
#[case::runway_body(RUNWAY, true, 1, "timeout", None)]
#[case::retry_headers(RUNWAY, false, 2, "timeout", None)]
#[case::retry_body(RUNWAY, true, 2, "timeout", None)]
#[case::request_timeout(MINIMAX, true, 1, "request_timeout", None)]
#[case::caller_timeout(MINIMAX, true, 1, "timeout", Some(r#""timeout":1"#))]
#[case::caller_request_timeout(RUNWAY, true, 1, "timeout", Some(r#""request_timeout":1"#))]
#[case::caller_stream_timeout(MINIMAX, true, 1, "timeout", Some(STREAM_TIMEOUT))]
#[tokio::test]
async fn speech_route_timeout(
    #[case] model: &str,
    #[case] partial: bool,
    #[case] attempts: usize,
    #[case] timeout_field: &str,
    #[case] caller_timeout: Option<&str>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://localhost:{port}");
    let (_socket, initial) = (attempts == 2).then(|| refused_provider(port)).unzip();
    let seconds: u8 = if caller_timeout.is_some() { 30 } else { 1 };
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{model}', api_base: '{base}', api_key: deployed, {timeout_field}: {seconds}}}"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), initial);
    let slow = async {
        let mut socket = accept_post(&listener).await;
        if partial {
            socket.write_all(TRUNCATED).await.unwrap();
        }
        sleep(Duration::from_secs(2)).await;
    };
    let body = caller_timeout.map_or_else(
        || SPEECH_BODY.to_owned(),
        |fields| format!(r#"{{"model":"tts","input":"hello","voice":"alloy",{fields}}}"#),
    );
    let request = post_json(state, SPEECH, &body);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, slow))
        .await
        .unwrap();
    if attempts == 2 {
        assert_envelope(response, 500, &JsonValue::from("internal_server_error")).await;
    } else {
        assert_envelope(response, 408, &JsonValue::Null).await;
    }
}

const STREAM_TIMEOUT: &str = r#""stream":true,"stream_timeout":1"#;
const TRUNCATED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{";

async fn accept_post(listener: &TcpListener) -> TcpStream {
    let (mut socket, _address) = listener.accept().await.unwrap();
    // Drain the entire POST so closing the socket sends a clean EOF instead of a reset.
    let request = receive(&mut socket).await;
    assert!(request.starts_with("POST "));
    socket
}

#[rstest]
#[case::minimax(MINIMAX, TRUNCATED)]
#[case::runway(RUNWAY, TRUNCATED)]
#[case::minimax_eof(MINIMAX, b"")]
#[case::runway_eof(RUNWAY, b"")]
#[case::minimax_parse(MINIMAX, b"not HTTP\r\n\r\n")]
#[case::runway_parse(RUNWAY, b"not HTTP\r\n\r\n")]
#[case::bad_header(RUNWAY, b"HTTP/1.1 200 OK\r\nno-colon\r\n\r\n")]
#[tokio::test]
async fn speech_submits_once(#[case] model: &str, #[case] answer: &[u8]) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = configured_routes(speech_config(&base, model), None, &Arc::default(), None);
    let respond = async {
        let mut socket = accept_post(&listener).await;
        socket.write_all(answer).await.unwrap();
    };
    let request = post_json(state, SPEECH, SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, respond))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    // A replay would leave a second submission queued, even if it timed out.
    timeout(Duration::from_millis(100), listener.accept())
        .await
        .unwrap_err();
}

#[rstest]
#[case::minimax(MINIMAX)]
#[case::runway(RUNWAY)]
#[tokio::test]
async fn speech_hides_echoed_key(#[case] model: &str) {
    let echo = "Authorization: Bearer deployed";
    let server = serve_each(vec![reply("429 Too Many Requests", &[], echo)]).unwrap();
    let base = format!("http://{}", server.address);
    let mut state = configured_routes(speech_config(&base, model), None, &Arc::default(), None);
    let hooks = FakeHooks::new();
    state.hooks = Arc::<FakeHooks>::clone(&hooks);
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        server.finish().unwrap()[0]
            .head
            .contains("authorization: Bearer deployed")
    );
    let body = body_json(response).await;
    let AudioFailure::Other(failure) = hooks.only_failure() else {
        panic!("expected the speech provider error")
    };
    assert!(!failure.message.contains("deployed"));
    assert!(!body.to_string().contains("deployed"));
    assert_eq!(
        body.pointer("/error/message").and_then(JsonValue::as_str),
        Some(failure.message.as_str())
    );
}

#[tokio::test]
async fn speech_statusless_error() {
    let server = serve_each(vec![reply("200 OK", &[], r#"{"status":"PENDING"}"#)]).unwrap();
    let base = format!("http://{}", server.address);
    let state = configured_routes(speech_config(&base, RUNWAY), None, &Arc::default(), None);
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_eq!(server.finish().unwrap().len(), 1);
    assert_envelope(response, 500, &JsonValue::Null).await;
}

#[rstest]
#[case::missing(r#"{"model":"tts","input":"hello"}"#)]
#[case::object(r#"{"model":"tts","input":"hello","voice":{"id":"echo"}}"#)]
#[tokio::test]
async fn speech_requires_named_voice(#[case] request: &str) {
    let config = speech_config("http://127.0.0.1:9", "openai/tts-1");
    let state = configured_routes(config, None, &Arc::default(), None);
    let response = post_json(state, SPEECH, request).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    let message = body.pointer("/error/message").and_then(JsonValue::as_str);
    assert_eq!(message, Some("the speech request has no voice"));
}

#[tokio::test]
async fn speech_invalid_task_timeout() {
    let mut config = speech_config("http://127.0.0.1:9", RUNWAY);
    let global = &mut config.sections.routing_timeouts.global;
    global.explicitly_set = true;
    global.seconds = -1.0_f64;
    let state = configured_routes(config, None, &Arc::default(), None);
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = body_json(response).await;
    assert_eq!(
        error.pointer("/error/message").and_then(JsonValue::as_str),
        Some("could not initialize the speech client")
    );
}

fn submission_limits() -> TransportLimits {
    let timeout = Duration::from_secs(1);
    TransportLimits {
        connect_timeout: timeout,
        read_timeout: timeout,
        ..TransportLimits::DEFAULT
    }
}

#[rstest]
#[case::reset(None, b"")]
#[case::httpx_disconnect(Some("LITELLM_HTTP2"), b"")]
#[case::httpx_truncated(Some("LITELLM_HTTP2"), TRUNCATED)]
#[case::httpx_invalid(Some("LITELLM_HTTP2"), b"HTTP/1.1 200 OK\r\nbad\r\n\r\n")]
#[case::yaml_transport(Some("DISABLE_AIOHTTP_TRANSPORT"), b"")]
#[case::invalid_chunk_size(
    Some("LITELLM_HTTP2"),
    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nZ\r\n"
)]
#[case::chunk_overflow(
    Some("LITELLM_HTTP2"),
    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10000000000000000\r\n"
)]
#[tokio::test]
async fn speech_protocol_retry(#[case] transport_flag: Option<&str>, #[case] first: &[u8]) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut config = speech_config(&base, MINIMAX);
    if let Some(flag) = transport_flag {
        config
            .environment_variables
            .insert(flag.to_owned(), Some(SecretString::from("true")));
    }
    let environment = BTreeMap::new();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let state = production_routes(config, None, &Arc::default(), None, (executor, environment));
    let serve_posts = async {
        let mut initial = accept_post(&listener).await;
        if transport_flag.is_some() {
            initial.write_all(first).await.unwrap();
        } else {
            initial.set_zero_linger().unwrap();
        }
        drop(initial);
        let mut retry = accept_post(&listener).await;
        retry.write_all(&reply("200 OK", &[], AUDIO)).await.unwrap();
    };
    let request = post_json(state, SPEECH, SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, serve_posts))
        .await
        .unwrap();
    assert_eq!(body_bytes(response).await, b"ID3");
}

#[tokio::test]
async fn speech_httpx_proxy_wildcard() {
    let proxy = RefusedPort::bind().unwrap();
    let upstream = serve_each(vec![reply("200 OK", &[], AUDIO)]).unwrap();
    let base = upstream.address;
    let address = proxy.address;
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{MINIMAX}', api_base: 'http://{base}', api_key: deployed, timeout: 1}}\nlitellm_settings: {{disable_aiohttp_transport: true}}\nenvironment_variables:\n  HTTP_PROXY: 'http://{address}'\n  NO_PROXY: 'other.example, *'"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_eq!(body_bytes(response).await, b"ID3");
    let calls = upstream.finish().unwrap();
    assert_eq!(calls[0].line, "POST /v1/t2a_v2 HTTP/1.1");
}

async fn write_progressing_reply(listener: &TcpListener, body: &[u8]) {
    let mut socket = accept_post(listener).await;
    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
    socket.write_all(head.as_bytes()).await.unwrap();
    // The chunks arrive within the idle timeout but take longer than one timeout interval in total.
    for chunk in body.chunks(body.len().div_ceil(4)) {
        sleep(Duration::from_millis(400)).await;
        socket.write_all(chunk).await.unwrap();
    }
}

#[rstest]
#[case::minimax(MINIMAX, AUDIO)]
#[case::runway(RUNWAY, "invalid")]
#[tokio::test]
async fn speech_progressing_post(#[case] model: &str, #[case] body: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = configured_routes(speech_config(&base, model), None, &Arc::default(), None);
    let progressing = write_progressing_reply(&listener, body.as_bytes());
    let request = post_json(state, SPEECH, SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, progressing))
        .await
        .unwrap();
    if model == MINIMAX {
        assert_eq!(body_bytes(response).await, b"ID3");
    } else {
        assert_envelope(response, 200, &JsonValue::Null).await;
    }
}

#[tokio::test]
async fn speech_retry_keeps_tls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (_socket, initial) = refused_provider(port);
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{MINIMAX}', api_base: 'https://localhost:{port}', api_key: deployed, ssl_verify: true, timeout: 1}}\nlitellm_settings: {{ssl_verify: false}}"
    );
    let state = configured_routes(
        config_with(&source, &[]),
        None,
        &Arc::default(),
        Some(initial),
    );
    let accept = async {
        let (socket, _peer) = listener.accept().await.unwrap();
        // Trusting the global setting would allow this self-signed certificate.
        speech_tls(b"http/1.1").accept(socket).await.unwrap_err();
    };
    let request = post_json(state, SPEECH, SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, accept))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[rstest]
#[case::initial(false)]
#[case::retry(true)]
#[tokio::test]
async fn speech_duplicate_id_tls(#[case] reset_first: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let params =
        format!("model: '{MINIMAX}', api_base: 'https://{address}', api_key: deployed, timeout: 1");
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{{params}, ssl_verify: false}}\n  - model_name: tts\n    litellm_params: {{{params}, ssl_verify: true}}"
    );
    let config = config_with(&source, &[]);
    let environment = BTreeMap::new();
    let mut executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    assert_eq!(
        executor.deployments[0].model_id,
        executor.deployments[1].model_id
    );
    executor.deployments[1].weight = 1;
    let mut insecure = ProxiedClient::outbound_for_deployment(
        &executor.client.policy,
        &config,
        &config.model_list[0],
        &environment,
    )
    .unwrap();
    insecure.limits = submission_limits();
    let state = production_routes(
        config,
        None,
        &Arc::default(),
        Some(insecure),
        (executor, environment),
    );
    let verify = reject_untrusted_connections(&listener, reset_first);
    let request = post_json(state, SPEECH, SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, verify))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

async fn reject_untrusted_connections(listener: &TcpListener, reset_first: bool) {
    let acceptor = speech_tls(b"http/1.1");
    let (initial, _peer) = listener.accept().await.unwrap();
    if reset_first {
        initial.set_zero_linger().unwrap();
        drop(initial);
    } else {
        acceptor.accept(initial).await.unwrap_err();
    }
    let (retry, _remote) = listener.accept().await.unwrap();
    acceptor.accept(retry).await.unwrap_err();
}

#[tokio::test]
async fn speech_http2_stream_reset() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{MINIMAX}', api_base: 'https://{address}', api_key: deployed, timeout: 2}}\nlitellm_settings: {{ssl_verify: false}}\nenvironment_variables: {{LITELLM_HTTP2: 'true'}}"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let serve_posts = Box::pin(async {
        let (initial, _first) = listener.accept().await.unwrap();
        let tls = speech_tls(b"h2").accept(initial).await.unwrap();
        let mut connection = handshake(tls).await.unwrap();
        let (request, mut sender) = connection.accept().await.unwrap().unwrap();
        assert_eq!(request.method(), "POST");
        sender.send_reset(Reason::PROTOCOL_ERROR);
        let retry = async {
            let (fresh, _second) = listener.accept().await.unwrap();
            let mut socket = speech_tls(b"http/1.1").accept(fresh).await.unwrap();
            assert!(receive(&mut socket).await.starts_with("POST "));
            socket
                .write_all(&reply("200 OK", &[], AUDIO))
                .await
                .unwrap();
        };
        // Poll the original connection to flush the reset while the new client reconnects.
        if let Either::Right((_closed, pending)) =
            select(Box::pin(retry), Box::pin(connection.accept())).await
        {
            pending.await;
        }
    });
    let request = post_json(state, SPEECH, SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(6), join(request, serve_posts))
        .await
        .unwrap();
    assert_eq!(body_bytes(response).await, b"ID3");
}

const TASK_HOST: &str = "api.dev.runwayml.com";
const LOWER_VERSION: &str = r#"{"x-runway-version":"2029-01-01"}"#;

pub(super) async fn runway_poll(proxy: &TcpListener, version: &str) -> TlsStream<TcpStream> {
    let (mut socket, _peer) = proxy.accept().await.unwrap();
    let tunnel = receive(&mut socket).await;
    assert!(tunnel.starts_with(&format!("CONNECT {TASK_HOST}:443 HTTP/1.1")));
    socket
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .unwrap();
    let mut tls = speech_tls(b"http/1.1").accept(socket).await.unwrap();
    let request = receive(&mut tls).await;
    assert!(request.starts_with("GET /v1/tasks/job HTTP/1.1"));
    assert!(request.contains("authorization: Bearer deployed"));
    assert!(request.contains(&format!("x-runway-version: {version}\r\n")));
    tls
}

#[derive(Clone, Copy)]
enum TaskFailure {
    Poll,
    Artifact,
    Failed,
}

async fn runway_response(proxy: &TcpListener, stage: TaskFailure, version: &str) {
    let mut poll = runway_poll(proxy, version).await;
    match stage {
        TaskFailure::Failed => {
            let body = r#"{"status":"FAILED","failure":"No deployments available"}"#;
            poll.write_all(&reply("200 OK", &[], body)).await.unwrap();
        }
        TaskFailure::Poll => sleep(Duration::from_secs(1)).await,
        TaskFailure::Artifact => stall_runway_artifact(&mut poll).await,
    }
}

async fn stall_runway_artifact(poll: &mut TlsStream<TcpStream>) {
    // A GET to the loopback artifact must bypass HTTPS_PROXY via NO_PROXY.
    let artifact = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = artifact.local_addr().unwrap();
    let done = format!(r#"{{"status":"SUCCEEDED","output":["https://{address}/audio"]}}"#);
    poll.write_all(&reply("200 OK", &[], &done)).await.unwrap();
    let (socket, _peer) = artifact.accept().await.unwrap();
    let mut tls = speech_tls(b"http/1.1").accept(socket).await.unwrap();
    let request = receive(&mut tls).await;
    assert!(request.starts_with("GET /audio HTTP/1.1"));
    assert!(!request.contains("authorization:"));
    tls.write_all(TRUNCATED).await.unwrap();
    sleep(Duration::from_secs(1)).await;
}

#[rstest]
#[case::poll(TaskFailure::Poll, 408, LOWER_VERSION, "2029-01-01, 2024-11-06")]
#[case::artifact(TaskFailure::Artifact, 408, LOWER_VERSION, "2029-01-01, 2024-11-06")]
#[case::failed(TaskFailure::Failed, 429, LOWER_VERSION, "2029-01-01, 2024-11-06")]
#[case::lower_first(
    TaskFailure::Failed,
    429,
    r#"{"x-runway-version":"2029-01-01","X-Runway-Version":"2028-04-04"}"#,
    "2029-01-01, 2028-04-04"
)]
#[case::canonical_first(
    TaskFailure::Failed,
    429,
    r#"{"X-Runway-Version":"2028-04-04","x-runway-version":"2029-01-01"}"#,
    "2028-04-04, 2029-01-01"
)]
#[tokio::test]
async fn speech_tls_task_errors(
    #[case] stage: TaskFailure,
    #[case] status: u16,
    #[case] headers: &str,
    #[case] version: &str,
) {
    let task = reply("200 OK", &[], r#"{"id":"job"}"#);
    let server = serve_each(vec![task]).unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = proxy.local_addr().unwrap();
    let base = server.address;
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{RUNWAY}', api_base: 'http://{base}', api_key: deployed, timeout: 2}}\nlitellm_settings: {{ssl_verify: false, request_timeout: 0.5}}\nenvironment_variables:\n  DISABLE_AIOHTTP_TRUST_ENV: 'true'\n  HTTPS_PROXY: 'http://{address}'\n  NO_PROXY: '127.0.0.1,.{TASK_HOST}'"
    );
    let mut state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let hooks = FakeHooks::new();
    state.hooks = Arc::<FakeHooks>::clone(&hooks);
    let body = format!(r#"{{"model":"tts","input":"hello","extra_headers":{headers}}}"#);
    let request = post_json(state, SPEECH, &body);
    let upstream = Box::pin(runway_response(&proxy, stage, version));
    let (response, ()) = timeout(Duration::from_secs(6), join(request, upstream))
        .await
        .unwrap();
    assert_envelope(response, status, &JsonValue::Null).await;
    let calls = server.finish().unwrap();
    assert!(
        calls[0]
            .head
            .contains(&format!("x-runway-version: {version}\r\n"))
    );
    let AudioFailure::Other(failure) = hooks.only_failure() else {
        panic!("expected the speech provider error")
    };
    assert_eq!(failure.code, status.to_string());
    assert!(!failure.message.contains("No deployments available"));
}

#[rstest]
#[case::minimax(MINIMAX, "nova", "", "female-yujie", Some("inherited"))]
#[case::runway(RUNWAY, "nova", "", "Serene", Some("inherited"))]
#[case::minimax_object(
    MINIMAX,
    "{voice_id: '', id: echo, name: nova}",
    "",
    "male-qn-jingying",
    Some("inherited")
)]
#[case::runway_object(
    RUNWAY,
    "{type: runway-preset, presetId: custom}",
    r#","voice":null,"extra_headers":null"#,
    "custom",
    Some("inherited")
)]
#[case::voice_from_env(
    MINIMAX,
    "os.environ/DEPLOYED_VOICE",
    "",
    "female-yujie",
    Some("inherited")
)]
#[case::replace_minimax(
    MINIMAX,
    "nova",
    r#","voice":"echo","response_format":"mp3","extra_headers":{"X-Provider":"caller"}"#,
    "male-qn-jingying",
    Some("caller")
)]
#[case::replace_runway(
    RUNWAY,
    "nova",
    r#","voice":"echo","extra_headers":{"X-Provider":"caller"}"#,
    "James",
    Some("caller")
)]
#[case::clear(RUNWAY, "nova", r#","extra_headers":{}"#, "Serene", None)]
#[tokio::test]
async fn speech_deployment_defaults(
    #[case] model: &str,
    #[case] voice: &str,
    #[case] fields: &str,
    #[case] expected: &str,
    #[case] header: Option<&str>,
) {
    let server = serve_each(vec![reply("200 OK", &[], AUDIO)]).unwrap();
    let base = server.address;
    let response_format = if model == MINIMAX {
        "\n      response_format: wav"
    } else {
        ""
    };
    let source = format!(
        "model_list:\n  - model_name: unrelated\n    litellm_params: {{model: '{MINIMAX}', voice: alloy}}\n  - model_name: tts\n    litellm_params:\n      model: '{model}'\n      api_base: 'http://{base}'\n      api_key: deployed\n      voice: {voice}\n      extra_headers: {{X-Provider: inherited, X-Deployment: present}}{response_format}"
    );
    let config = config_with(&source, &[("DEPLOYED_VOICE", "nova")]);
    let state = configured_routes(config, None, &Arc::default(), None);
    let request = format!(r#"{{"model":"tts","input":"hello"{fields}}}"#);
    let response = post_json(state, SPEECH, &request).await;
    let calls = server.finish().unwrap();
    let sent = calls.first().unwrap();
    let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
    let field = if model == MINIMAX {
        assert_eq!(body_bytes(response).await, b"ID3");
        let expected_format = if fields.contains("response_format") {
            "mp3"
        } else {
            "wav"
        };
        assert_eq!(
            payload
                .pointer("/audio_setting/format")
                .and_then(JsonValue::as_str),
            Some(expected_format)
        );
        "/voice_setting/voice_id"
    } else {
        assert_envelope(response, 500, &JsonValue::Null).await;
        "/voice/presetId"
    };
    assert_eq!(
        payload.pointer(field).and_then(JsonValue::as_str),
        Some(expected)
    );
    let provider = sent
        .head
        .lines()
        .find_map(|line| line.strip_prefix("x-provider: "));
    assert_eq!(provider, header);
    assert_eq!(
        sent.head.contains("x-deployment: present"),
        header == Some("inherited")
    );
}

#[tokio::test]
async fn speech_deployment_limits() {
    let large = "v".repeat(0xF000);
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params:\n      model: '{MINIMAX}'\n      api_base: 'http://127.0.0.1:9'\n      api_key: deployed\n      extra_headers: {{X-Provider: '{large}'}}"
    );
    let state = configured_routes(config_with(&source, &[]), None, &Arc::default(), None);
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/param").and_then(JsonValue::as_str),
        Some("extra_headers")
    );
}

#[test]
fn speech_deployment_voice_env_error() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let source = "model_list:\n  - model_name: tts\n    litellm_params: {model: minimax/speech-02-hd, voice: os.environ/DEPLOYED_VOICE}";
    let Err(ConfigError::MissingEnvironment { variable, path }) = loader.load(source) else {
        panic!("a missing deployment voice environment variable must fail the config load");
    };
    assert_eq!(variable, "DEPLOYED_VOICE");
    assert_eq!(path, "model_list.0.litellm_params.voice");
}
