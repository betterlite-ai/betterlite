#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::{Config, GeneralSettings, LiteLlmParams, ProxyTrust};
use betterlite_core::api::deepgram::transcription::request::API_KEY_VARIABLE;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::read_request;
use betterlite_http_fixture::server::serve_each;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::join;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};

use super::support::{
    BodyPreparation, FakeHooks, NoHooks, SPEECH_BODY, body_bytes, body_json, config_with, post,
    post_json, transcription_form,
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

fn configured_routes(
    config: Config,
    key: Option<&str>,
    reader: &Arc<RecordingReader>,
    first_client: Option<ProxiedClient>,
) -> AudioState {
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut client = executor.client.clone();
    if let Some(initial) = first_client {
        let id = executor.deployments.first().unwrap().model_id.clone();
        client.deployments = Arc::new(BTreeMap::from([(id, initial)]));
    }
    let mut dependencies =
        shared(Arc::clone(&executor.model_cost), client, BTreeMap::new()).unwrap();
    let local = key
        .into_iter()
        .map(|name| (name.to_owned(), String::from("shadowed")))
        .collect();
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
            executor: Arc::new(server),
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
    let client =
        ProxiedClient::build(builder, &Arc::new(policy), TransportLimits::DEFAULT).unwrap();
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

const MINIMAX: &str = "minimax/speech-02-hd";
const RUNWAY: &str = "runwayml/eleven_multilingual_v2";
const SPEECH: &str = "/v1/audio/speech";
const AUDIO: &str = r#"{"status":0,"data":{"audio":"494433"}}"#;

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

async fn assert_envelope(response: Response, status: u16, kind: &JsonValue) {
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
    let proxied = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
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
#[case::minimax(MINIMAX, false, 1)]
#[case::runway(RUNWAY, false, 1)]
#[case::minimax_body(MINIMAX, true, 1)]
#[case::runway_body(RUNWAY, true, 1)]
#[case::retry_headers(RUNWAY, false, 2)]
#[case::retry_body(RUNWAY, true, 2)]
#[tokio::test]
async fn speech_route_timeout(#[case] model: &str, #[case] partial: bool, #[case] attempts: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://localhost:{port}");
    let (_socket, initial) = (attempts == 2).then(|| refused_provider(port)).unzip();
    let state = configured_routes(speech_config(&base, model), None, &Arc::default(), initial);
    let slow = async {
        let mut socket = accept_post(&listener).await;
        if partial {
            socket.write_all(TRUNCATED).await.unwrap();
        }
        sleep(Duration::from_secs(2)).await;
    };
    let request = post_json(state, SPEECH, SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, slow))
        .await
        .unwrap();
    if attempts == 2 {
        assert_envelope(response, 500, &JsonValue::from("internal_server_error")).await;
    } else {
        assert_envelope(response, 408, &JsonValue::Null).await;
    }
}

const TRUNCATED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{";

async fn accept_post(listener: &TcpListener) -> TcpStream {
    let (mut socket, _address) = listener.accept().await.unwrap();
    // Drain the entire POST so closing the socket sends a clean EOF instead of a reset.
    let mut buffer = Vec::new();
    while read_request(&mut buffer.as_slice()).is_err() {
        assert!(buffer.len() < 8192);
        assert_ne!(socket.read_buf(&mut buffer).await.unwrap(), 0);
    }
    assert!(buffer.starts_with(b"POST "));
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
