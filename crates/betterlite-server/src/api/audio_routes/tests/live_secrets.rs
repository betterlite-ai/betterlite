use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::speech::request::SpeechOptions;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use tokio::sync::Mutex as AsyncMutex;

use super::upstream::{Upstream, loaded_state, serve};
use crate::api::audio_routes::calls::{AudioCalls as _, SpeechCallInput, TranscriptionCallInput};
use crate::api::audio_routes::production::ProductionCalls;
use crate::server::chat_setup::vertex_embedding::tests::test_vertex_mint;
use crate::state::ServerState;

// the deployment names no key, so the speech and transcription branches read OPENAI_API_KEY through these secrets
fn keyless_state(base: &str, model: &str, secrets: LiveSecrets) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: model\n    litellm_params: {{model: '{model}', api_base: '{base}', timeout: 5}}\n"
    );
    loaded_state(&source, Some(secrets))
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
