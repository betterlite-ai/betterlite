use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::studio_identity::{DEFAULT_API_BASE, Settings as StudioSettings};
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_credential_sources::vertex_settings::AdcEnvironment;
use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_contracts::config::Environment;
use betterlite_core::api::realtime_contracts::error::HeaderMap;
use betterlite_core::api::realtime_contracts::events::RealtimeResponseTransformInput;
use betterlite_core::api::vertex_chirp::target::{AccessTokenFuture, AccessTokenResolver};
use betterlite_core::meta_muse_realtime::request::{Monotonic, Sleep};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json as ContractJson;
use betterlite_vertex::chirp_backend::lifecycle::{ChirpClock, SpeechClientFactory};
use betterlite_vertex::chirp_stream::client::{
    ClientFuture, RecognizedStream, RequestSink, ResponseSource, SpeechStreamingClient,
};
use betterlite_vertex::chirp_stream::error::ChirpStreamError;
use betterlite_vertex::chirp_stream::target::SpeechStreamingTarget;
use futures_util::future::BoxFuture;
use google_cloud_speech_v2::model::{StreamingRecognizeRequest, StreamingRecognizeResponse};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio::time::timeout;

use super::super::ProviderRealtimeSettings;
use super::super::chirp::{ChirpBackends, SystemChirpClock};

pub(super) const LIVE_MODEL: &str = "gemini-2.5-flash";
pub(super) const TRANSCRIBE_MODEL: &str = "gemini/gemini-3.5-transcribe-live";
pub(super) const CHIRP_MODEL: &str = "chirp_2";
pub(super) const PROJECT: &str = "project";
pub(super) const LOCATION: &str = "us-central1";
pub(super) const ENVIRONMENT_KEY: &str = "env-key";
pub(super) const CONFIGURE_COMMAND: &str = r#"{"kind":"configure","model":"chirp_2","language_codes":["en-US"],"sample_rate_hertz":24000}"#;
pub(super) const CONFIGURED_EVENT: &str = r#"{"kind":"configured"}"#;

const CATALOG: &str = r#"{
    "gemini-2.5-flash": {"litellm_provider": "gemini", "mode": "realtime"},
    "gemini/gemini-3.5-transcribe-live": {"litellm_provider": "gemini", "mode": "audio_transcription"},
    "vertex_ai/chirp_2": {"litellm_provider": "vertex_ai", "mode": "audio_transcription", "supported_endpoints": ["/v1/audio/transcriptions", "/v1/realtime"]},
    "vertex_ai/gemini-2.5-flash": {"litellm_provider": "vertex_ai", "mode": "realtime", "supported_regions": ["us-central1"]}
}"#;

pub(super) fn catalog() -> Arc<ModelCatalog> {
    Arc::new(
        ModelCatalog::parse(CATALOG.as_bytes(), UnknownFields::Reject)
            .expect("the test catalog parses"),
    )
}

pub(super) fn settings() -> ProviderRealtimeSettings {
    ProviderRealtimeSettings {
        catalog: catalog(),
        limits: ApiLimits::default(),
        studio: StudioSettings {
            environment_key: Some(secret(ENVIRONMENT_KEY)),
            generic_api_key: None,
            api_base: DEFAULT_API_BASE.to_owned(),
        },
        vertex: VertexSettings {
            project: Some("setting-project".to_owned()),
            location: Some("europe-west4".to_owned()),
            credentials: None,
            adc: AdcEnvironment::default(),
            default_video_duration_seconds: 8,
        },
        schema: SchemaSettings::default(),
        defer_setup: true,
    }
}

pub(super) fn secret(value: &str) -> SecretString {
    SecretString::from(value.to_owned())
}

pub(super) fn headers() -> HeaderMap {
    HeaderMap::from([("x-caller".to_owned(), ContractJson::Text("kept".to_owned()))])
}

pub(super) fn environment<'env>(
    model: &'env str,
    api_key: Option<&'env str>,
    headers: &'env HeaderMap,
) -> Environment<'env> {
    Environment {
        headers,
        model,
        api_key,
    }
}

pub(super) fn transform_input() -> RealtimeResponseTransformInput {
    RealtimeResponseTransformInput {
        session_configuration_request: None,
        current_output_item_id: None,
        current_response_id: None,
        current_delta_chunks: None,
        current_item_chunks: None,
        current_conversation_id: None,
        current_delta_type: None,
    }
}

pub(super) fn events(response: &ContractJson) -> &[ContractJson] {
    let ContractJson::List(events) = response else {
        panic!("the response is an event list");
    };
    events
}

pub(super) fn event_types(response: &ContractJson) -> Vec<&str> {
    events(response)
        .iter()
        .map(|event| {
            let ContractJson::Text(kind) = field(event, "type") else {
                panic!("an event names its type as text");
            };
            kind.as_str()
        })
        .collect()
}

pub(super) fn field<'value>(event: &'value ContractJson, name: &str) -> &'value ContractJson {
    let ContractJson::Object(fields) = event else {
        panic!("the event is a JSON object");
    };
    fields
        .get(name)
        .unwrap_or_else(|| panic!("the event carries {name}"))
}

pub(super) fn pacing_fakes(ticks: &[f64]) -> (Monotonic, Sleep, Arc<Mutex<Vec<f64>>>) {
    let readings: VecDeque<f64> = ticks.iter().copied().collect();
    let clock_readings = Arc::new(Mutex::new(readings));
    let delays: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
    let clock = Arc::new(move || {
        clock_readings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default()
    });
    let recorded = Arc::clone(&delays);
    let sleep = Arc::new(move |delay: f64| -> BoxFuture<'static, ()> {
        recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(delay);
        Box::pin(async {})
    });
    (clock, sleep, delays)
}

pub(super) struct FixedToken;

impl AccessTokenResolver for FixedToken {
    fn resolve_access_token(&self) -> AccessTokenFuture<'_> {
        Box::pin(async { Ok(secret("tok")) })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RecordedTarget {
    pub api_endpoint: String,
    pub recognizer: String,
}

#[derive(Default)]
pub(super) struct ChirpRecorder {
    targets: Mutex<Vec<RecordedTarget>>,
    tokens: Mutex<Vec<String>>,
    audio: Mutex<Vec<Vec<u8>>>,
    configured: Mutex<Vec<bool>>,
    opened: AtomicUsize,
    closed: AtomicUsize,
}

impl ChirpRecorder {
    pub(super) fn targets(&self) -> Vec<RecordedTarget> {
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn tokens(&self) -> Vec<String> {
        self.tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn audio(&self) -> Vec<Vec<u8>> {
        self.audio
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn configured(&self) -> Vec<bool> {
        self.configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }

    pub(super) fn closed(&self) -> usize {
        self.closed.load(Ordering::SeqCst)
    }
}

pub(super) struct RecordingChirpFactory {
    recorder: Arc<ChirpRecorder>,
}

impl SpeechClientFactory for RecordingChirpFactory {
    fn open<'client>(
        &'client self,
        target: &'client SpeechStreamingTarget,
        token: SecretString,
    ) -> ClientFuture<'client, Result<Arc<dyn SpeechStreamingClient>, ChirpStreamError>> {
        Box::pin(async move {
            self.recorder
                .targets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(RecordedTarget {
                    api_endpoint: target.api_endpoint.clone(),
                    recognizer: target.recognizer.clone(),
                });
            self.recorder
                .tokens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(token.expose_secret().to_owned());
            self.recorder.opened.fetch_add(1, Ordering::SeqCst);
            let client: Arc<dyn SpeechStreamingClient> = Arc::new(RecordingStreamingClient {
                recorder: Arc::clone(&self.recorder),
            });
            Ok(client)
        })
    }
}

struct RecordingStreamingClient {
    recorder: Arc<ChirpRecorder>,
}

impl SpeechStreamingClient for RecordingStreamingClient {
    fn streaming_recognize(&self) -> Result<RecognizedStream, ChirpStreamError> {
        Ok(RecognizedStream {
            requests: Box::new(AudioSink {
                recorder: Arc::clone(&self.recorder),
            }),
            responses: Box::new(PendingResponses),
        })
    }

    fn close(&self) {
        self.recorder.closed.fetch_add(1, Ordering::SeqCst);
    }
}

struct AudioSink {
    recorder: Arc<ChirpRecorder>,
}

impl RequestSink for AudioSink {
    fn send(
        &mut self,
        request: StreamingRecognizeRequest,
    ) -> ClientFuture<'_, Result<(), ChirpStreamError>> {
        Box::pin(async move {
            self.recorder
                .configured
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request.streaming_config().is_some());
            if let Some(audio) = request.audio()
                && !audio.is_empty()
            {
                self.recorder
                    .audio
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(audio.to_vec());
            }
            Ok(())
        })
    }
}

// the relay waits on the provider's responses until the session closes and cancels the wait
struct PendingResponses;

impl ResponseSource for PendingResponses {
    fn next_response(
        &mut self,
    ) -> ClientFuture<'_, Option<Result<StreamingRecognizeResponse, ChirpStreamError>>> {
        Box::pin(std::future::pending())
    }
}

pub(super) fn chirp_backends() -> (Arc<ChirpRecorder>, ChirpBackends) {
    let recorder = Arc::new(ChirpRecorder::default());
    let factory: Arc<dyn SpeechClientFactory> = Arc::new(RecordingChirpFactory {
        recorder: Arc::clone(&recorder),
    });
    let clock: Arc<dyn ChirpClock> = Arc::new(SystemChirpClock);
    (
        recorder,
        ChirpBackends {
            clients: factory,
            clock,
        },
    )
}

pub(super) async fn wait_for<Counted>(counted: Counted, expected: usize)
where
    Counted: Fn() -> usize,
{
    timeout(Duration::from_secs(5), async move {
        while counted() < expected {
            yield_now().await;
        }
    })
    .await
    .expect("the backend reaches the expected state");
}
