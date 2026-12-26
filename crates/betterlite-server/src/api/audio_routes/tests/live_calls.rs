use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::sync::Mutex as AsyncMutex;

use crate::api::audio_routes::calls::{
    AudioCalls as _, AudioFailure, ServedTranscription, TranscriptionCallInput,
};
use crate::api::audio_routes::production::ProductionCalls;
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::vertex_embedding::tests::test_vertex_mint;
use crate::server::shared_state::shared;
use crate::state::ServerState;

// one deployment row, and a LiveSecrets whose reader answers the hosted names and whose live map answers the rest
pub(super) struct Live<'test> {
    pub(super) model: &'test str,
    pub(super) api_key: Option<&'test str>,
    pub(super) api_base: Option<&'test str>,
    pub(super) recording: &'test Arc<RecordingReader>,
    pub(super) hosted: &'test [&'test str],
    pub(super) map: BTreeMap<String, String>,
}

pub(super) fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(recording)
}

pub(super) fn production_calls(live: Live<'_>) -> ProductionCalls<ServerState> {
    let model = live.model;
    let key = live
        .api_key
        .map_or_else(String::new, |text| format!(", api_key: {text}"));
    let base = live
        .api_base
        .map_or_else(String::new, |url| format!(", api_base: '{url}'"));
    let source = format!(
        "model_list:\n  - model_name: model\n    litellm_params: {{model: '{model}', timeout: 5{key}{base}}}\n"
    );
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let mut dependencies = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    dependencies.live_secrets = live_with_reader(
        Arc::clone(live.recording),
        Some(live.hosted.iter().map(|name| (*name).to_owned()).collect()),
        Arc::new(AsyncMutex::new(live.map)),
    );
    ProductionCalls {
        executor: Arc::new(ServerState::new(
            &config,
            Arc::new(executor),
            Arc::new(dependencies),
        )),
        vertex_mint: test_vertex_mint(),
        cache: Arc::default(),
    }
}

pub(super) async fn transcribe(
    calls: &ProductionCalls<ServerState>,
) -> Result<ServedTranscription, AudioFailure> {
    let data: JsonObject = serde_json::from_str(r#"{"model":"model"}"#).unwrap();
    let upload = ProcessedAudioFile {
        filename: String::from("sample.wav"),
        file_content: b"audio-bytes".to_vec(),
        content_type: String::from("audio/wav"),
    };
    let input = TranscriptionCallInput {
        model: "model",
        data: &data,
        upload: &upload,
    };
    calls.transcription(input).await
}

// one upstream request answered 200 with this body
pub(super) fn upstream(content_type: &str, body: &str) -> (Serving, String) {
    let answer = reply("200 OK", &[("content-type", content_type)], body);
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    (serving, base)
}
