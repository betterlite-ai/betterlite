#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::{GeneralSettings, LiteLlmParams};
use betterlite_core::api::deepgram::transcription::request::API_KEY_VARIABLE;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::future::join;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};

use super::support::{
    BodyPreparation, NoHooks, SPEECH_BODY, body_bytes, body_json, config_with, post, post_json,
    transcription_form,
};
use crate::api::audio_routes::AudioState;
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
    configured_routes(&source, Some(key), reader)
}

fn configured_routes(source: &str, key: Option<&str>, reader: &Arc<RecordingReader>) -> AudioState {
    let config = config_with(source, &[]);
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut dependencies = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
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

fn speech_state(base: &str, model: &str, reader: &Arc<RecordingReader>) -> AudioState {
    let source = format!(
        "model_list:\n  - model_name: tts\n    litellm_params: {{model: '{model}', api_base: '{base}', api_key: deployed, timeout: 1}}\n"
    );
    configured_routes(&source, None, reader)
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
    let state = speech_state(&base, model, &reader);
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

#[rstest]
#[case::disconnected(Vec::new())]
#[case::truncated(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{".to_vec())]
#[case::protocol(b"not HTTP\r\n\r\n".to_vec())]
#[tokio::test]
async fn speech_reconnects(#[case] first: Vec<u8>) {
    let server = serve_each(vec![first, reply("200 OK", &[], AUDIO)]).unwrap();
    let base = format!("http://{}", server.address);
    let state = speech_state(&base, MINIMAX, &Arc::default());
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    let sent = server.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].body, sent[1].body);
    assert_eq!(body_bytes(response).await, b"ID3");
}

#[tokio::test]
async fn speech_connection_exhausted() {
    let server = serve_each(vec![Vec::new(), Vec::new()]).unwrap();
    let base = format!("http://{}", server.address);
    let state = speech_state(&base, RUNWAY, &Arc::default());
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_eq!(server.finish().unwrap().len(), 2);
    assert_envelope(response, 500, &JsonValue::from("internal_server_error")).await;
}

#[rstest]
#[case::minimax(MINIMAX, false)]
#[case::runway(RUNWAY, false)]
#[case::minimax_body(MINIMAX, true)]
#[case::runway_body(RUNWAY, true)]
#[tokio::test]
async fn speech_route_timeout(#[case] model: &str, #[case] partial: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = speech_state(&base, model, &Arc::default());
    let slow = async {
        let (mut socket, _address) = listener.accept().await.unwrap();
        let mut buffer = [0_u8; 2048];
        assert_ne!(socket.read(&mut buffer).await.unwrap(), 0);
        if partial {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{")
                .await
                .unwrap();
        }
        sleep(Duration::from_secs(2)).await;
    };
    let request = post_json(state, SPEECH, SPEECH_BODY);
    let (response, ()) = timeout(Duration::from_secs(5), join(request, slow))
        .await
        .unwrap();
    assert_envelope(response, 408, &JsonValue::Null).await;
}

#[tokio::test]
async fn speech_statusless_error() {
    let server = serve_each(vec![reply("200 OK", &[], r#"{"status":"PENDING"}"#)]).unwrap();
    let base = format!("http://{}", server.address);
    let state = speech_state(&base, RUNWAY, &Arc::default());
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_eq!(server.finish().unwrap().len(), 1);
    assert_envelope(response, 500, &JsonValue::Null).await;
}

#[rstest]
#[case::missing(r#"{"model":"tts","input":"hello"}"#)]
#[case::object(r#"{"model":"tts","input":"hello","voice":{"id":"echo"}}"#)]
#[tokio::test]
async fn speech_requires_named_voice(#[case] request: &str) {
    let state = speech_state("http://127.0.0.1:9", "openai/tts-1", &Arc::default());
    let response = post_json(state, SPEECH, request).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    let message = body.pointer("/error/message").and_then(JsonValue::as_str);
    assert_eq!(message, Some("the speech request has no voice"));
}
