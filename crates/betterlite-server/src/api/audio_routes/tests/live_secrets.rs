#![cfg(test)]

use std::str;
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use rstest::rstest;

use super::provider_reads::configured_routes;
use super::support::{
    Part, SPEECH_BODY, body_bytes, body_json, config_with, multipart, post, post_json,
    transcription_form,
};
use crate::api::audio_routes::AudioState;
use crate::api::audio_routes::production::upstream::{Upstream, serve};

const KEY: &str = "OPENAI_API_KEY";
const ORGANIZATION: &str = "OPENAI_ORGANIZATION";
const PROJECT: &str = "OPENAI_PROJECT";
const SPEECH: &str = "/v1/audio/speech";
const TRANSCRIPTION: &str = "/v1/audio/transcriptions";

fn routes(base: &str, hosted: Option<&str>, reader: &Arc<RecordingReader>) -> AudioState {
    let source = format!(
        "model_list:
  - model_name: tts
    litellm_params: {{model: openai/tts-1, api_base: '{base}/v1', timeout: 5}}
  - model_name: whisper
    litellm_params: {{model: openai/whisper-1, api_base: '{base}/v1', timeout: 5}}
environment_variables: {{OPENAI_API_KEY: local, OPENAI_BASE_URL: '{base}/fallback/v1'}}"
    );
    let config = config_with(&source, &[(KEY, "startup")]);
    configured_routes(config, hosted, reader, None)
}

fn keyed_form(name: &str, filename: Option<&str>, key: &str) -> (String, Vec<u8>) {
    multipart(&[
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"whisper",
        },
        Part {
            name,
            filename,
            content_type: None,
            value: key.as_bytes(),
        },
        Part {
            name: "file",
            filename: Some("a.wav"),
            content_type: Some("audio/wav"),
            value: b"RIFF-wav",
        },
    ])
}

async fn upload(state: AudioState, (content_type, payload): (String, Vec<u8>)) {
    let response = post(
        state,
        TRANSCRIPTION,
        &[("content-type", &content_type)],
        None,
        Body::from(payload),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body.pointer("/text").unwrap().as_str(), Some("Hello"));
}

#[rstest]
#[case::speech(SPEECH, "audio/mpeg", "audio")]
#[case::transcription(TRANSCRIPTION, "application/json", r#"{"text":"Hello"}"#)]
#[tokio::test]
async fn live_routes_rotate_the_hosted_key(
    #[case] path: &str,
    #[case] media: &'static str,
    #[case] body: &'static str,
) {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body,
        media,
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = Arc::new(RecordingReader::default());
    let state = routes(&base, Some(KEY), &reader);
    set_key(&reader, "first");
    send(state.clone(), path).await;
    set_key(&reader, "rotated");
    send(state, path).await;
    server.shutdown().await;
    let calls = upstream.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].path, path);
    assert_eq!(calls[1].path, path);
    assert_eq!(calls[0].headers["authorization"], "Bearer first");
    assert_eq!(calls[1].headers["authorization"], "Bearer rotated");
    assert_eq!(*reader.reads.lock().unwrap(), [KEY, KEY]);
}

fn set_key(reader: &RecordingReader, key: &str) {
    reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), key.to_owned());
}

async fn send(state: AudioState, path: &str) {
    if path == SPEECH {
        let response = post_json(state, path, SPEECH_BODY).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_bytes(response).await, b"audio");
    } else {
        upload(state, transcription_form("whisper")).await;
    }
}

#[tokio::test]
async fn live_multipart_key_skips_the_manager_and_stays_out_of_the_form() {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body: r#"{"text":"Hello"}"#,
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = Arc::new(RecordingReader::default());
    set_key(&reader, "unused");
    upload(
        routes(&base, Some(KEY), &reader),
        keyed_form("api_key", None, "caller-key"),
    )
    .await;
    server.shutdown().await;
    let calls = upstream.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].headers["authorization"], "Bearer caller-key");
    let form = str::from_utf8(&calls[0].body).unwrap();
    assert!(form.contains("whisper-1"));
    assert!(!form.contains("caller-key"));
    assert!(!form.contains("api_key"));
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[rstest]
#[case::list("api_key[]", None)]
#[case::upload("api_key", Some("credential.txt"))]
#[tokio::test]
async fn live_multipart_rejects_non_text_keys_before_lookup(
    #[case] name: &str,
    #[case] filename: Option<&str>,
) {
    let reader = Arc::new(RecordingReader::default());
    set_key(&reader, "managed");
    let state = routes("http://127.0.0.1:9", None, &reader);
    let (content_type, payload) = keyed_form(name, filename, "private-value");
    let response = post(
        state,
        TRANSCRIPTION,
        &[("content-type", &content_type)],
        None,
        Body::from(payload),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = body_json(response).await;
    assert_eq!(
        error.pointer("/error/param").unwrap().as_str(),
        Some("api_key")
    );
    assert_eq!(
        error.pointer("/error/type").unwrap().as_str(),
        Some("invalid_request_error")
    );
    assert_eq!(error.pointer("/error/code").unwrap().as_str(), Some("400"));
    assert!(!error.to_string().contains("private-value"));
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_hosted_vllm_transcription_rejects_missing_api_base() {
    let reader = Arc::new(RecordingReader::default());
    let source = "model_list:\n  - model_name: whisper\n    litellm_params: {model: hosted_vllm/whisper-1, api_key: deployed, timeout: 5}";
    let state = configured_routes(config_with(source, &[]), None, &reader, None);
    let (content_type, payload) = transcription_form("whisper");
    let response = post(
        state,
        TRANSCRIPTION,
        &[("content-type", &content_type)],
        None,
        Body::from(payload),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = body_json(response).await;
    let message = error.pointer("/error/message").unwrap().as_str().unwrap();
    assert!(message.contains("api_base"));
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_transcription_keeps_a_deployment_key_and_reads_organization() {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body: r#"{"text":"Hello"}"#,
        media: "application/json",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = Arc::new(RecordingReader::default());
    set_key(&reader, "unused");
    let source = format!(
        "model_list:
  - model_name: whisper
    litellm_params: {{model: openai/whisper-1, api_base: '{base}/v1', api_key: deployed, timeout: 5}}
environment_variables: {{OPENAI_BASE_URL: '{base}/fallback/v1'}}"
    );
    let config = config_with(&source, &[]);
    let state = configured_routes(config, None, &reader, None);
    upload(state.clone(), transcription_form("whisper")).await;
    upload(state.clone(), keyed_form("api_key", None, "caller-key")).await;
    upload(state, keyed_form("api_key", None, "")).await;
    server.shutdown().await;
    let calls = upstream.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].path, TRANSCRIPTION);
    assert_eq!(calls[0].headers["authorization"], "Bearer deployed");
    assert_eq!(calls[1].headers["authorization"], "Bearer caller-key");
    assert_eq!(calls[2].headers["authorization"], "Bearer deployed");
    assert_eq!(*reader.reads.lock().unwrap(), [ORGANIZATION; 3]);
}

#[rstest]
#[case::organization(r#""organization":"org-test""#, &[KEY, PROJECT], "Bearer managed")]
#[case::project(r#""project":"proj-test""#, &[KEY, ORGANIZATION], "Bearer managed")]
#[case::both(r#""organization":"org-test","project":"proj-test""#, &[KEY], "Bearer managed")]
#[case::explicit(r#""api_key":"caller","organization":"org-test","project":"proj-test""#, &[], "Bearer caller")]
#[case::empty(r#""organization":"","project":"""#, &[KEY, ORGANIZATION, PROJECT], "Bearer managed")]
#[case::null(r#""organization":null,"project":null"#, &[KEY, ORGANIZATION, PROJECT], "Bearer managed")]
#[tokio::test]
async fn live_speech_reads_only_unsupplied_scopes(
    #[case] fields: &str,
    #[case] expected: &[&str],
    #[case] authorization: &str,
) {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body: "audio",
        media: "audio/mpeg",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = Arc::new(RecordingReader::default());
    set_key(&reader, "managed");
    let body = format!(r#"{{"model":"tts","input":"hello","voice":"alloy",{fields}}}"#);
    let response = post_json(routes(&base, None, &reader), SPEECH, &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_bytes(response).await, b"audio");
    server.shutdown().await;
    assert_eq!(reader.reads.lock().unwrap().as_slice(), expected);
    let calls = upstream.calls.lock().unwrap();
    assert_eq!(calls[0].headers["authorization"], authorization);
    assert!(!calls[0].headers.contains_key("openai-organization"));
    assert!(!calls[0].headers.contains_key("openai-project"));
}

#[rstest]
#[case("organization")]
#[case("project")]
#[tokio::test]
async fn live_speech_rejects_non_text_scopes_before_lookup(#[case] field: &str) {
    let reader = Arc::new(RecordingReader::default());
    let state = routes("http://127.0.0.1:9", None, &reader);
    let body = format!(r#"{{"model":"tts","input":"hello","voice":"alloy","{field}":true}}"#);
    let response = post_json(state, SPEECH, &body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = body_json(response).await;
    assert_eq!(error.pointer("/error/param").unwrap().as_str(), Some(field));
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_speech_reports_missing_credentials_after_scope_reads() {
    let reader = Arc::new(RecordingReader::default());
    let source = "model_list:\n  - model_name: tts\n    litellm_params: {model: openai/tts-1, api_base: 'http://127.0.0.1:9/v1'}";
    let state = configured_routes(config_with(source, &[]), None, &reader, None);
    let response = post_json(state, SPEECH, SPEECH_BODY).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = body_json(response).await;
    let message = error.pointer("/error/message").unwrap().as_str().unwrap();
    assert!(message.contains("api_key client option"));
    assert_eq!(*reader.reads.lock().unwrap(), [KEY, ORGANIZATION, PROJECT]);
}

#[tokio::test]
async fn live_unhosted_key_comes_from_shared_environment() {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body: "audio",
        media: "audio/mpeg",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = Arc::new(RecordingReader::default());
    set_key(&reader, "unused");
    send(routes(&base, Some(PROJECT), &reader), SPEECH).await;
    server.shutdown().await;
    let calls = upstream.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].headers["authorization"], "Bearer local");
    assert_eq!(*reader.reads.lock().unwrap(), [PROJECT]);
}

#[tokio::test]
async fn live_base_replaces_the_default_and_keeps_a_deployment_key() {
    let upstream = Upstream {
        calls: Arc::default(),
        status: StatusCode::OK,
        body: "audio",
        media: "audio/mpeg",
        location: None,
    };
    let (base, mut server) = serve(upstream.clone()).await;
    let reader = Arc::new(RecordingReader::default());
    let name = "OPENAI_BASE_URL";
    reader
        .answers
        .lock()
        .unwrap()
        .insert(name.to_owned(), format!("{base}/v1"));
    let source = "model_list:\n  - model_name: tts\n    litellm_params: {model: openai/tts-1, api_key: deployed, timeout: 5}";
    let config = config_with(source, &[(name, "http://127.0.0.1:9/stale")]);
    send(configured_routes(config, None, &reader, None), SPEECH).await;
    server.shutdown().await;
    let calls = upstream.calls.lock().unwrap().clone();
    assert_eq!(calls[0].path, SPEECH);
    assert_eq!(calls[0].headers["authorization"], "Bearer deployed");
    assert_eq!(*reader.reads.lock().unwrap(), [name, ORGANIZATION, PROJECT]);
}
