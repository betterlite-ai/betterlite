#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::types::{GeneralSettings, LiteLlmParams};
use betterlite_core::api::deepgram::transcription::request::API_KEY_VARIABLE;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::sync::Mutex as AsyncMutex;

use super::support::{
    BodyPreparation, NoHooks, SPEECH_BODY, body_bytes, config_with, post, post_json,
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
    let config = config_with(&source, &[]);
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut dependencies = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    let local = BTreeMap::from([(key.to_owned(), String::from("shadowed"))]);
    dependencies.live_secrets = live_with_reader(
        Arc::clone(reader),
        Some(vec![key.to_owned()]),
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
