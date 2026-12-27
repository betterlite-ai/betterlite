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

use crate::api::audio_routes::calls::{AudioCalls as _, TranscriptionCallInput};
use crate::api::audio_routes::production::ProductionCalls;
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::vertex_embedding::tests::test_vertex_mint;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const MODEL: &str = "watsonx/whisper-large-v3-turbo";
const REPLY: &str = r#"{"text":"hello"}"#;

// the reader answers the hosted names and the live map the rest, as LiveSecrets reads them at the call
struct Live<'test> {
    api_base: Option<&'test str>,
    recording: &'test Arc<RecordingReader>,
    hosted: &'test [&'test str],
    map: BTreeMap<String, String>,
}

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(recording)
}

fn production_calls(live: Live<'_>) -> ProductionCalls<ServerState> {
    let base = live
        .api_base
        .map_or_else(String::new, |url| format!(", api_base: '{url}'"));
    let source = format!(
        "model_list:\n  - model_name: model\n    litellm_params: {{model: '{MODEL}', api_key: key, timeout: 5{base}}}\n"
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

async fn transcribe(calls: &ProductionCalls<ServerState>) -> Option<String> {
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
    calls.transcription(input).await.unwrap().response.text
}

fn upstream() -> (Serving, String) {
    let answer = reply("200 OK", &[("content-type", "application/json")], REPLY);
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    (serving, base)
}

#[tokio::test]
async fn watsonx_reads_a_manager_token_is_sent_as_bearer() {
    let (serving, base) = upstream();
    let recording = reader(&[("WATSONX_TOKEN", "vault-token")]);
    let calls = production_calls(Live {
        api_base: Some(&base),
        recording: &recording,
        hosted: &["WATSONX_TOKEN"],
        map: BTreeMap::new(),
    });
    assert_eq!(transcribe(&calls).await.as_deref(), Some("hello"));
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer vault-token"),
        "{}",
        sent.head
    );
    let reads = recording.reads.lock().unwrap().clone();
    assert_eq!(reads, ["WATSONX_TOKEN"]);
}

#[tokio::test]
async fn watsonx_reads_a_live_map_base_is_where_the_request_goes() {
    let (serving, base) = upstream();
    let recording = reader(&[("WATSONX_TOKEN", "vault-token")]);
    let calls = production_calls(Live {
        api_base: None,
        recording: &recording,
        hosted: &["WATSONX_TOKEN"],
        map: BTreeMap::from([(String::from("WATSONX_URL"), base)]),
    });
    assert_eq!(transcribe(&calls).await.as_deref(), Some("hello"));
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line
            .starts_with("POST /ml/v1/audio/transcriptions?version="),
        "{}",
        sent.line
    );
}

#[tokio::test]
async fn watsonx_reads_no_project_region_or_space_name() {
    let (serving, base) = upstream();
    let recording = reader(&[("WATSONX_TOKEN", "vault-token"), ("WATSONX_URL", &base)]);
    let calls = production_calls(Live {
        api_base: None,
        recording: &recording,
        hosted: &[
            "WATSONX_TOKEN",
            "WATSONX_ZENAPIKEY",
            "WATSONX_API_BASE",
            "WATSONX_URL",
            "WATSONX_PROJECT_ID",
            "WATSONX_REGION",
            "WATSONX_DEPLOYMENT_SPACE_ID",
        ],
        map: BTreeMap::new(),
    });
    assert_eq!(transcribe(&calls).await.as_deref(), Some("hello"));
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /ml/v1/audio/transcriptions"));
    let reads = recording.reads.lock().unwrap().clone();
    assert_eq!(
        reads,
        [
            "WATSONX_TOKEN",
            "WATSONX_ZENAPIKEY",
            "WATSONX_API_BASE",
            "WATSONX_URL",
        ]
    );
}
