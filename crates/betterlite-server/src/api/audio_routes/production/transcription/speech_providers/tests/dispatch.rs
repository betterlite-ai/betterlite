#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the route tests boot the proxy and check the upstream multipart request and downstream reply in one scenario"
)]

use std::collections::BTreeMap;
use std::str;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::speech::request::{SpeechFormat, SpeechOptions};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use crate::api::audio_routes::calls::{
    AudioCalls, AudioFailure, HttpFailure, ServedSpeech, ServedTranscription, SpeechCallInput,
    TranscriptionCallInput, generic_failure,
};
use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::{AudioState, router as audio_router};
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::vertex_embedding::tests::test_vertex_mint;
use crate::server::shared_state::shared;
use crate::state::ServerState;

#[derive(Clone)]
struct Captured {
    path: String,
    query: Option<String>,
    headers: HeaderMap,
    body: Vec<u8>,
}

#[derive(Clone)]
struct Upstream {
    calls: Arc<Mutex<Vec<Captured>>>,
    status: StatusCode,
    body: &'static str,
    media: &'static str,
    location: Option<&'static str>,
}

async fn respond(State(upstream): State<Upstream>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let query = request.uri().query().map(str::to_owned);
    let headers = request.headers().clone();
    let body = to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
    let response = match path.as_str() {
        "/v1/files" => r#"{"id":"file-id"}"#,
        "/v1/transcriptions" => r#"{"id":"trans-id"}"#,
        "/v1/transcriptions/trans-id" => r#"{"status":"completed"}"#,
        _ => upstream.body,
    };
    upstream.calls.lock().unwrap().push(Captured {
        path,
        query,
        headers,
        body: body.to_vec(),
    });
    let mut builder = Response::builder()
        .status(upstream.status)
        .header("content-type", upstream.media);
    if let Some(location) = upstream.location {
        builder = builder.header("location", location);
    }
    builder.body(Body::from(response)).unwrap()
}

async fn serve(upstream: Upstream) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(respond).with_state(upstream);
    let mut server = JoinSet::new();
    server.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, server)
}

fn server_state(base: &str, model: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: model\n    litellm_params: {{model: '{model}', api_base: '{base}', api_key: key, timeout: 5}}\n"
    );
    loaded_state(&source, None)
}

// the deployment names no key, so the speech and transcription branches read OPENAI_API_KEY through these secrets
fn keyless_state(base: &str, model: &str, secrets: LiveSecrets) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: model\n    litellm_params: {{model: '{model}', api_base: '{base}', timeout: 5}}\n"
    );
    loaded_state(&source, Some(secrets))
}

fn loaded_state(source: &str, secrets: Option<LiveSecrets>) -> Arc<ServerState> {
    let environment = BTreeMap::from([
        (String::from("AWS_ACCESS_KEY_ID"), String::from("access")),
        (
            String::from("AWS_SECRET_ACCESS_KEY"),
            String::from("secret"),
        ),
        (String::from("AWS_REGION_NAME"), String::from("eu-west-1")),
        (String::from("WATSONX_TOKEN"), String::from("envtoken")),
        (
            String::from("WATSONX_PROJECT_ID"),
            String::from("unused-env-project"),
        ),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let mut dependencies = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    if let Some(live) = secrets {
        dependencies.live_secrets = live;
    }
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(dependencies),
    ))
}

#[tokio::test]
async fn executor_only_rejects_unavailable_providers() {
    let state = server_state("https://upstream.invalid", "elevenlabs/scribe_v1");
    let calls = ProductionCalls {
        executor: Arc::clone(&state.executor),
        vertex_mint: test_vertex_mint(),
    };
    let speech = calls
        .speech(SpeechCallInput {
            model: "model",
            input: "hello",
            voice: "Joanna",
            options: &SpeechOptions::default(),
        })
        .await;
    let Err(AudioFailure::Other(speech_error)) = speech else {
        panic!("executor-only speech requires a supported provider");
    };
    assert_eq!(speech_error.code, "400");

    let transcription = calls
        .transcription(TranscriptionCallInput {
            model: "model",
            data: &JsonObject::new(),
            upload: &ProcessedAudioFile {
                filename: String::from("audio.wav"),
                file_content: b"wave".to_vec(),
                content_type: String::from("audio/wav"),
            },
        })
        .await;
    let Err(AudioFailure::Other(transcription_error)) = transcription else {
        panic!("executor-only transcription requires a supported provider");
    };
    assert_eq!(transcription_error.code, "400");
}

#[tokio::test]
async fn an_unknown_model_names_the_model_param() {
    let calls = ProductionCalls {
        executor: server_state("https://upstream.invalid", "openai/tts-1"),
        vertex_mint: test_vertex_mint(),
    };
    let speech = calls
        .speech(SpeechCallInput {
            model: "missing",
            input: "hello",
            voice: "Joanna",
            options: &SpeechOptions::default(),
        })
        .await;
    let Err(AudioFailure::Other(error)) = speech else {
        panic!("a model no model_list entry names fails the call");
    };
    assert!(
        error
            .message
            .contains("no model_list entry is named missing")
    );
    assert_eq!(error.param.as_deref(), Some("model"));
    assert_eq!(error.code, "400");
}

#[tokio::test]
async fn vertex_speech_propagates_missing_credentials() {
    let operations = ProductionCalls {
        executor: server_state("https://upstream.invalid", "vertex_ai/text-to-speech"),
        vertex_mint: test_vertex_mint(),
    };
    let options = SpeechOptions {
        response_format: Some(SpeechFormat::Mp3),
        speed: None,
        instructions: None,
        extra_headers: IndexMap::new(),
    };
    let result = operations
        .speech(SpeechCallInput {
            model: "model",
            input: "hello",
            voice: "Joanna",
            options: &options,
        })
        .await;
    assert!(matches!(result, Err(AudioFailure::Other(_))));
}

#[tokio::test]
async fn vertex_transcription_propagates_missing_credentials() {
    let operations = ProductionCalls {
        executor: server_state("https://upstream.invalid", "vertex_ai/gemini-2.0-flash"),
        vertex_mint: test_vertex_mint(),
    };
    let data: JsonObject = serde_json::from_str(r#"{"language":"en"}"#).unwrap();
    let upload = ProcessedAudioFile {
        filename: String::from("audio.wav"),
        file_content: b"wave".to_vec(),
        content_type: String::from("audio/wav"),
    };
    let result = operations
        .transcription(TranscriptionCallInput {
            model: "model",
            data: &data,
            upload: &upload,
        })
        .await;
    assert!(matches!(result, Err(AudioFailure::Other(_))));
}

#[rstest]
#[case::elevenlabs(
    "elevenlabs/eleven_multilingual_v2",
    "/v1/text-to-speech/Joanna",
    "xi-api-key",
    "key"
)]
#[case::polly("aws_polly/polly", "/v1/speech", "content-type", "application/json")]
#[case::openai("openai/tts-1", "/audio/speech", "authorization", "Bearer key")]
#[tokio::test]
async fn speech_providers_live_speech(
    #[case] model: &str,
    #[case] path: &str,
    #[case] header: &str,
    #[case] expected: &str,
) {
    let upstream = Upstream {
        calls: Arc::new(Mutex::new(Vec::new())),
        status: StatusCode::OK,
        body: "audio",
        media: "audio/mpeg",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let operations = ProductionCalls {
        executor: server_state(&base, model),
        vertex_mint: test_vertex_mint(),
    };
    let options = SpeechOptions {
        response_format: Some(SpeechFormat::Mp3),
        speed: None,
        instructions: None,
        extra_headers: IndexMap::from([(String::from("x-caller"), String::from("test"))]),
    };
    let reply = operations
        .speech(SpeechCallInput {
            model: "model",
            input: "hello",
            voice: "Joanna",
            options: &options,
        })
        .await
        .unwrap();
    assert_eq!(reply.content_type.as_deref(), Some("audio/mpeg"));
    let chunks = reply.body.collect::<Vec<_>>().await;
    let bytes: Vec<u8> = chunks.into_iter().flat_map(Result::unwrap).collect();
    assert_eq!(bytes, b"audio");
    assert_speech_request(&upstream, model, path, header, expected);
    server.shutdown().await;
}

fn assert_speech_request(
    upstream: &Upstream,
    model: &str,
    path: &str,
    header: &str,
    expected: &str,
) {
    let captured = upstream.calls.lock().unwrap();
    let first = captured.first().unwrap();
    assert_eq!(first.path, path);
    assert_eq!(first.headers.get(header).unwrap(), expected);
    assert!(str::from_utf8(&first.body).unwrap().contains("hello"));
    if model.starts_with("elevenlabs/") {
        assert_eq!(first.headers.get("x-caller").unwrap(), "test");
    }
    if model.starts_with("aws_polly/") {
        assert!(
            first
                .headers
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("/eu-west-1/polly/aws4_request")
        );
    }
    drop(captured);
}

#[rstest]
#[case::elevenlabs("elevenlabs/scribe_v1", "/v1/speech-to-text", r#"{"text":"hello"}"#)]
#[case::deepgram(
    "deepgram/nova-2",
    "/listen",
    r#"{"metadata":{"duration":1},"results":{"channels":[{"alternatives":[{"transcript":"hello","confidence":0.9}]}]}}"#
)]
#[case::hosted_vllm(
    "hosted_vllm/whisper-1",
    "/v1/audio/transcriptions",
    r#"{"text":"hello"}"#
)]
#[case::openai("openai/whisper-1", "/audio/transcriptions", r#"{"text":"hello"}"#)]
#[case::soniox("soniox/soniox", "/v1/files", r#"{"tokens":[{"text":"hello"}]}"#)]
#[case::watsonx(
    "watsonx/whisper-large-v3-turbo",
    "/ml/v1/audio/transcriptions",
    r#"{"text":"hello"}"#
)]
#[tokio::test]
async fn speech_providers_live_transcription(
    #[case] model: &str,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let upstream = Upstream {
        calls: Arc::new(Mutex::new(Vec::new())),
        status: StatusCode::OK,
        body,
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let operations = ProductionCalls {
        executor: server_state(&base, model),
        vertex_mint: test_vertex_mint(),
    };
    let data: JsonObject =
        serde_json::from_str(r#"{"model":"model","language":"en","user":"default_user_id"}"#)
            .unwrap();
    let upload = ProcessedAudioFile {
        filename: String::from("audio.wav"),
        file_content: b"wave".to_vec(),
        content_type: String::from("audio/wav"),
    };
    let reply = operations
        .transcription(TranscriptionCallInput {
            model: "model",
            data: &data,
            upload: &upload,
        })
        .await
        .unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hello"));
    assert_transcription_request(&upstream, model, path);
    server.shutdown().await;
}

fn assert_transcription_request(upstream: &Upstream, model: &str, path: &str) {
    let captured = upstream.calls.lock().unwrap();
    let first = captured.first().unwrap();
    assert_eq!(first.path, path);
    assert!(str::from_utf8(&first.body).unwrap().contains("wave"));
    match model.split_once('/') {
        Some(("elevenlabs", _)) => assert_elevenlabs_transcription(&first.body),
        Some(("deepgram", _)) => assert_deepgram_transcription(first),
        Some(("watsonx", _)) => assert_watsonx_transcription(first),
        _ => {}
    }
    drop(captured);
}

fn assert_elevenlabs_transcription(body: &[u8]) {
    let body_text = str::from_utf8(body).unwrap();
    assert!(body_text.contains("language_code"));
    assert!(!body_text.contains("name=\"user\""));
}

fn assert_deepgram_transcription(first: &Captured) {
    assert_eq!(first.query.as_deref(), Some("model=nova-2"));
    assert_eq!(first.body, b"wave");
    assert_eq!(
        first.headers.get("content-type").unwrap(),
        "application/octet-stream"
    );
}

fn assert_watsonx_transcription(first: &Captured) {
    assert_eq!(first.query.as_deref(), Some("version=2024-03-13"));
    assert_eq!(
        first.headers.get("authorization").unwrap(),
        "Bearer envtoken"
    );
    let body = str::from_utf8(&first.body).unwrap();
    assert!(body.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo"));
    assert!(body.contains("name=\"language\"\r\n\r\nen"));
    assert!(!body.contains("name=\"project_id\""));
    assert!(!body.contains("name=\"space_id\""));
}

#[tokio::test]
async fn watsonx_transcription_route_forwards_form_fields_and_project() {
    let upstream = Upstream {
        calls: Arc::new(Mutex::new(Vec::new())),
        status: StatusCode::OK,
        body: r#"{"text":"hello","usage":{"type":"usage","total_tokens":3},"model":"ignored-upstream-model","duration":1,"segments":[]}"#,
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let operations = ProductionCalls {
        executor: server_state(&base, "watsonx/whisper-large-v3-turbo"),
        vertex_mint: test_vertex_mint(),
    };
    let data: JsonObject = serde_json::from_str(
        r#"{"model":"model","language":"en","prompt":"hello","response_format":"verbose_json","timestamp_granularities":["word"],"temperature":1,"project_id":"project-fixture","space_id":"space-fixture","user":"default_user_id"}"#,
    )
    .unwrap();
    let upload = ProcessedAudioFile {
        filename: String::from("sample.wav"),
        file_content: b"audio-bytes".to_vec(),
        content_type: String::from("audio/wav"),
    };
    let reply = operations
        .transcription(TranscriptionCallInput {
            model: "model",
            data: &data,
            upload: &upload,
        })
        .await
        .unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hello"));
    let extra = serde_json::to_string(&reply.response.extra).unwrap();
    assert!(extra.contains("\"usage\":"));
    assert!(extra.contains("\"duration\":1"));
    assert!(extra.contains("\"segments\":[]"));
    assert!(!extra.contains("\"model\":"));
    let captured = upstream.calls.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    let first = captured.first().unwrap();
    assert_eq!(first.path, "/ml/v1/audio/transcriptions");
    assert_eq!(first.query.as_deref(), Some("version=2024-03-13"));
    assert_eq!(
        first.headers.get("authorization").unwrap(),
        "Bearer envtoken"
    );
    assert!(
        first
            .headers
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("multipart/form-data; boundary=")
    );
    let body = str::from_utf8(&first.body).unwrap();
    assert!(body.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo"));
    assert!(body.contains("name=\"project_id\"\r\n\r\nproject-fixture"));
    assert!(!body.contains("name=\"space_id\""));
    assert!(body.contains("name=\"language\"\r\n\r\nen"));
    assert!(body.contains("name=\"prompt\"\r\n\r\nhello"));
    assert!(body.contains("name=\"response_format\"\r\n\r\nverbose_json"));
    assert!(body.contains("name=\"temperature\"\r\n\r\n1"));
    assert!(body.contains("name=\"timestamp_granularities\"\r\n\r\nword"));
    assert!(body.contains("name=\"file\"; filename=\"sample.wav\""));
    assert!(body.contains("Content-Type: audio/wav"));
    assert!(body.contains("audio-bytes"));
    let model = body.find("name=\"model\"").unwrap();
    let project = body.find("name=\"project_id\"").unwrap();
    let language = body.find("name=\"language\"").unwrap();
    let prompt = body.find("name=\"prompt\"").unwrap();
    let response_format = body.find("name=\"response_format\"").unwrap();
    let temperature = body.find("name=\"temperature\"").unwrap();
    let timestamps = body.find("name=\"timestamp_granularities\"").unwrap();
    let file = body.find("name=\"file\"").unwrap();
    assert!(
        model < project
            && project < language
            && language < prompt
            && prompt < response_format
            && response_format < temperature
            && temperature < timestamps
            && timestamps < file
    );
    server.shutdown().await;
}

#[tokio::test]
async fn watsonx_audio_redirect_is_not_followed() {
    let upstream = Upstream {
        calls: Arc::new(Mutex::new(Vec::new())),
        status: StatusCode::TEMPORARY_REDIRECT,
        body: "",
        media: "application/json",
        location: Some("/redirected"),
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let operations = ProductionCalls {
        executor: server_state(&base, "watsonx/whisper-large-v3-turbo"),
        vertex_mint: test_vertex_mint(),
    };
    let data: JsonObject = serde_json::from_str(r#"{"model":"model","language":"en"}"#).unwrap();
    let upload = ProcessedAudioFile {
        filename: String::from("audio.wav"),
        file_content: b"audio".to_vec(),
        content_type: String::from("audio/wav"),
    };
    let result = operations
        .transcription(TranscriptionCallInput {
            model: "model",
            data: &data,
            upload: &upload,
        })
        .await;
    assert!(result.is_err());
    server.shutdown().await;
    let captured = upstream.calls.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/ml/v1/audio/transcriptions");
    drop(captured);
}

#[tokio::test]
async fn watsonx_transcription_route_forwards_only_space() {
    let upstream = Upstream {
        calls: Arc::new(Mutex::new(Vec::new())),
        status: StatusCode::OK,
        body: r#"{"text":"hello","usage":{"total_tokens":3}}"#,
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let operations = ProductionCalls {
        executor: server_state(&base, "watsonx/whisper-large-v3-turbo"),
        vertex_mint: test_vertex_mint(),
    };
    let data: JsonObject =
        serde_json::from_str(r#"{"model":"model","space_id":"space-fixture"}"#).unwrap();
    let upload = ProcessedAudioFile {
        filename: String::from("sample.wav"),
        file_content: b"audio-bytes".to_vec(),
        content_type: String::from("audio/wav"),
    };
    let reply = operations
        .transcription(TranscriptionCallInput {
            model: "model",
            data: &data,
            upload: &upload,
        })
        .await
        .unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hello"));
    let captured = upstream.calls.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    let first = captured.first().unwrap();
    assert_eq!(first.path, "/ml/v1/audio/transcriptions");
    assert_eq!(first.query.as_deref(), Some("version=2024-03-13"));
    let body = str::from_utf8(&first.body).unwrap();
    assert!(body.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo"));
    assert!(body.contains("name=\"space_id\"\r\n\r\nspace-fixture"));
    assert!(!body.contains("name=\"project_id\""));
    assert!(!body.contains("name=\"language\""));
    server.shutdown().await;
}

#[tokio::test]
async fn watsonx_transcription_route_preserves_provider_error_mapping() {
    let upstream = Upstream {
        calls: Arc::new(Mutex::new(Vec::new())),
        status: StatusCode::BAD_REQUEST,
        body: r#"{"errors":[{"code":"bad_request","message":"model is required"}]}"#,
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let operations = ProductionCalls {
        executor: server_state(&base, "watsonx/whisper-large-v3-turbo"),
        vertex_mint: test_vertex_mint(),
    };
    let data: JsonObject = serde_json::from_str(r#"{"model":"model"}"#).unwrap();
    let upload = ProcessedAudioFile {
        filename: String::from("sample.wav"),
        file_content: b"audio-bytes".to_vec(),
        content_type: String::from("audio/wav"),
    };
    let Err(failure) = operations
        .transcription(TranscriptionCallInput {
            model: "model",
            data: &data,
            upload: &upload,
        })
        .await
    else {
        panic!("the provider refusal fails the call");
    };
    let AudioFailure::Other(error) = failure else {
        panic!("the audio route answers a provider refusal with the proxy envelope");
    };
    assert_eq!(error.error_type, "");
    assert!(error.param.is_none());
    assert_eq!(error.code, "400");
    assert!(error.message.contains("model is required"));
    assert_eq!(upstream.calls.lock().unwrap().len(), 1);
    server.shutdown().await;
}

struct RecordingCalls {
    spoken: AtomicBool,
}

#[async_trait]
impl AudioCalls for RecordingCalls {
    async fn speech(&self, _call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure> {
        self.spoken.store(true, Ordering::SeqCst);
        Err(AudioFailure::Other(generic_failure(
            String::from("the provider call was not expected"),
            None,
            None,
            None,
            None,
        )))
    }

    async fn transcription(
        &self,
        _call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure> {
        Err(unexpected_transcription())
    }
}

fn unexpected_transcription() -> AudioFailure {
    AudioFailure::Http(Box::new(HttpFailure {
        status: 500,
        detail: String::from("the speech route never transcribes"),
        headers: HeaderMap::new(),
    }))
}

#[tokio::test]
async fn speech_route_refuses_ref_audio_before_the_provider() {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("model_list:\n  - model_name: voice\n    litellm_params: {model: 'mistral/voxtral-mini-tts-2603', api_base: 'http://127.0.0.1:9/v1', api_key: mistral-key}\n")
        .unwrap();
    let calls = Arc::new(RecordingCalls {
        spoken: AtomicBool::new(false),
    });
    let shared: Arc<dyn AudioCalls> = Arc::<RecordingCalls>::clone(&calls);
    let state = AudioState {
        config: Arc::new(config),
        user_model: None,
        calls: shared,
        hooks: None,
        upload_closes: Arc::new(AtomicUsize::new(0)),
    };
    let request = Request::builder()
        .method("POST")
        .uri("/v1/audio/speech")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"voice","input":"hello","voice":"alloy","ref_audio":"data:audio/wav;base64,AA"}"#,
        ))
        .unwrap();
    let response = audio_router(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let payload = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body: JsonObject = serde_json::from_slice(&payload).unwrap();
    let Some(Json::Object(error)) = body.get("error") else {
        panic!("expected a proxy error envelope");
    };
    assert_eq!(
        error.get("param"),
        Some(&Json::Text(String::from("ref_audio")))
    );
    assert_eq!(error.get("code"), Some(&Json::Text(String::from("400"))));
    let message = String::from("the speech endpoint does not support the parameter ref_audio");
    assert_eq!(error.get("message"), Some(&Json::Text(message)));
    assert!(!calls.spoken.load(Ordering::SeqCst));
}

// a read_only Vault manager hosting these names over a live map holding the rest
fn vault_secrets(
    reader: &Arc<RecordingReader>,
    hosted: &[&str],
    map: &[(&str, &str)],
) -> LiveSecrets {
    let environment: BTreeMap<String, String> = map
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    live_with_reader(
        Arc::clone(reader),
        Some(hosted.iter().map(|name| (*name).to_owned()).collect()),
        Arc::new(AsyncMutex::new(environment)),
    )
}

fn holding(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let reader = RecordingReader::default();
    reader.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(reader)
}

fn audio_upstream(body: &'static str, media: &'static str) -> Upstream {
    Upstream {
        calls: Arc::new(Mutex::new(Vec::new())),
        status: StatusCode::OK,
        body,
        media,
        location: None,
    }
}

async fn speak(calls: &ProductionCalls<ServerState>) {
    calls
        .speech(SpeechCallInput {
            model: "model",
            input: "hello",
            voice: "alloy",
            options: &SpeechOptions::default(),
        })
        .await
        .unwrap();
}

fn authorization(upstream: &Upstream, index: usize) -> String {
    let captured = upstream.calls.lock().unwrap();
    let value = captured[index].headers.get("authorization").unwrap();
    value.to_str().unwrap().to_owned()
}

#[tokio::test]
async fn live_speech_sends_the_vault_key_and_its_rotation() {
    let upstream = audio_upstream("audio", "audio/mpeg");
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = holding(&[("OPENAI_API_KEY", "sk-vault-first")]);
    let secrets = vault_secrets(
        &reader,
        &["OPENAI_API_KEY"],
        &[("OPENAI_API_KEY", "sk-map")],
    );
    let calls = ProductionCalls {
        executor: keyless_state(&base, "openai/tts-1", secrets),
        vertex_mint: test_vertex_mint(),
    };
    speak(&calls).await;
    reader.answers.lock().unwrap().insert(
        String::from("OPENAI_API_KEY"),
        String::from("sk-vault-second"),
    );
    speak(&calls).await;
    assert_eq!(authorization(&upstream, 0), "Bearer sk-vault-first");
    assert_eq!(authorization(&upstream, 1), "Bearer sk-vault-second");
    assert_eq!(upstream.calls.lock().unwrap()[0].path, "/audio/speech");
    server.shutdown().await;
}

#[tokio::test]
async fn live_transcription_sends_the_vault_key() {
    let upstream = audio_upstream(r#"{"text":"hello"}"#, "application/json");
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = holding(&[("OPENAI_API_KEY", "sk-vault")]);
    let secrets = vault_secrets(&reader, &["OPENAI_API_KEY"], &[]);
    let calls = ProductionCalls {
        executor: keyless_state(&base, "openai/whisper-1", secrets),
        vertex_mint: test_vertex_mint(),
    };
    let data: JsonObject = serde_json::from_str(r#"{"model":"model"}"#).unwrap();
    let upload = ProcessedAudioFile {
        filename: String::from("audio.wav"),
        file_content: b"wave".to_vec(),
        content_type: String::from("audio/wav"),
    };
    let reply = calls
        .transcription(TranscriptionCallInput {
            model: "model",
            data: &data,
            upload: &upload,
        })
        .await
        .unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hello"));
    assert_eq!(authorization(&upstream, 0), "Bearer sk-vault");
    assert_eq!(*reader.reads.lock().unwrap(), ["OPENAI_API_KEY"]);
    server.shutdown().await;
}

#[tokio::test]
async fn live_a_key_outside_hosted_keys_comes_from_the_map() {
    let upstream = audio_upstream("audio", "audio/mpeg");
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = holding(&[("OPENAI_API_KEY", "sk-unread")]);
    let secrets = vault_secrets(
        &reader,
        &["OPENAI_PROJECT"],
        &[("OPENAI_API_KEY", "sk-map")],
    );
    let calls = ProductionCalls {
        executor: keyless_state(&base, "openai/tts-1", secrets),
        vertex_mint: test_vertex_mint(),
    };
    speak(&calls).await;
    assert_eq!(authorization(&upstream, 0), "Bearer sk-map");
    assert_eq!(*reader.reads.lock().unwrap(), ["OPENAI_PROJECT"]);
    server.shutdown().await;
}
