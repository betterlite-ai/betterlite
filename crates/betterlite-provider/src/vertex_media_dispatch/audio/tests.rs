#![cfg(test)]
use super::{Audio, AudioError, Target};
use crate::api::rerank_operations::logging::logging_state;
use crate::operation::OperationError;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_credential_sources::vertex_settings::AdcEnvironment;
use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_core::api::vertex_media_bindings::SpeechInput;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Extra;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::reasoning_models::DropParams;
use betterlite_openai::speech::request::SpeechOptions;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_redact::secret::Redactor;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_interactions::mint::{MintAccessToken, MintFuture};
use chrono::Utc;
use http::HeaderMap;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

struct Fixture {
    path: &'static str,
    fragment: &'static str,
    reply: &'static str,
}

impl MintAccessToken for Fixture {
    fn mint<'mint>(
        &'mint self,
        credentials: Option<&'mint ConfiguredCredentials>,
        project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        assert_eq!(
            credentials.and_then(ConfiguredCredentials::as_text),
            Some("configured")
        );
        assert_eq!(project, Some("demo-project"));
        Box::pin(ready(Ok(AccessToken {
            token: SecretString::from("access"),
            project: String::from("demo-project"),
        })))
    }
}
impl TranscriptionTransport for Fixture {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        std::future::ready(()).await;
        assert_eq!(request.url.host_str(), Some("vertex.test"));
        assert_eq!(request.url.path(), self.path);
        assert_eq!(request.deadline, Duration::from_secs(8));
        assert!(request.headers.get("authorization").unwrap().is_sensitive());
        assert_eq!(
            request.headers.get("authorization").unwrap(),
            "Bearer access"
        );
        assert_eq!(
            request.headers.get("x-goog-user-project").unwrap(),
            "demo-project"
        );
        let RequestBody::Json(body) = request.body else {
            panic!("expected json");
        };
        assert!(String::from_utf8(body).unwrap().contains(self.fragment));
        Ok(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: self.reply.as_bytes().to_vec(),
        })
    }
}
fn target() -> Target {
    let params = VertexParams {
        ai_project: Some("demo-project"),
        project: None,
        location: None,
        ai_location: None,
        credentials: None,
        ai_credentials: None,
    };
    let defaults = VertexSettings {
        project: None,
        location: Some("us-east1".to_owned()),
        credentials: Some(ConfiguredCredentials::Text(SecretString::from(
            "configured",
        ))),
        adc: AdcEnvironment::default(),
        default_video_duration_seconds: 8,
    };
    Target::resolve(params, &defaults, Some("https://vertex.test"))
}

fn speech_env(redactor: &Redactor) -> PrePostEnv<'_> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    }
}

async fn speech_reply(model: &str, voice: &str, fixture: &Fixture) -> SpeechResponse {
    let catalog = BundledCatalog::default().get();
    let audio = Audio {
        mint: fixture,
        transport: fixture,
        catalog: &catalog,
        target: target(),
        drop: DropParams::default(),
    };
    let selected: SpeechVoice = serde_json::from_str(voice).unwrap();
    let redactor = Redactor::new(4).unwrap();
    let env = speech_env(&redactor);
    let mut state = logging_state(&redactor, "speech", model, "test", &Extra::new()).unwrap();
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    audio
        .speech(
            SpeechInput {
                model,
                input: "hello",
                voice: Some(&selected),
                options: &SpeechOptions::default(),
                api_key: Some(&SecretString::from("ignored")),
                client: None,
                timeout: Duration::from_secs(8),
                aspeech: model != "lyria-002",
            },
            &mut log,
        )
        .await
        .unwrap()
}

fn deployment_case() -> (ChatDeployment, Fixture, VertexSettings, Arc<ModelCatalog>) {
    let source = "
model_list:
  - model_name: speaker
    litellm_params: {model: vertex_ai/test, api_base: https://vertex.test}
";
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let mut deployment = ChatDeployment::resolve(
        config.model_list.first().unwrap(),
        &OpenAiDefaults::default(),
    )
    .unwrap();
    deployment.vertex_location = Some(String::from("us-east1"));
    deployment.vertex_project = Some(String::from("deployment"));
    deployment.vertex_credentials = Some(SecretString::from("trusted"));
    let fixture = Fixture {
        path: "/",
        fragment: "",
        reply: "",
    };
    let catalog = BundledCatalog::default().get();
    let settings = VertexSettings {
        project: Some(String::from("fallback")),
        location: None,
        credentials: None,
        adc: AdcEnvironment::default(),
        default_video_duration_seconds: 8,
    };
    (deployment, fixture, settings, catalog)
}

#[rstest]
#[case::object_voice_name(
    "tts",
    r#"{"name":"fr-FR-A","languageCode":"de-DE"}"#,
    "/",
    r#""languageCode":"fr-FR""#,
    r#"{"audioContent":"SUQz"}"#
)]
#[case::empty_voice_object("tts", "{}", "/", "en-US-Studio-O", r#"{"audioContent":"SUQz"}"#)]
#[case::lyria(
    "lyria-002",
    r#""alloy""#,
    "/v1/projects/demo-project/locations/us-east1/publishers/google/models/lyria-002:predict",
    r#""prompt":"hello""#,
    r#"{"predictions":[{"audioContent":"SUQz"}]}"#
)]
#[tokio::test]
async fn credential_propagation(
    #[case] model: &str,
    #[case] voice: &str,
    #[case] path: &'static str,
    #[case] fragment: &'static str,
    #[case] reply: &'static str,
) {
    let fixture = Fixture {
        path,
        fragment,
        reply,
    };
    let response = speech_reply(model, voice, &fixture).await;
    assert_eq!(response.content_type.as_deref(), Some("audio/mpeg"));
    assert_eq!(response.content(20).await.unwrap(), b"ID3");
}
#[rstest]
#[case::recognition(
    "chirp_3",
    "/v2/projects/demo-project/locations/us-east1/recognizers/_:recognize",
    r#"{"results":[{"alternatives":[{"transcript":"hello"}]}]}"#
)]
#[case::gemini(
    "gemini-transcribe",
    "/v1/projects/demo-project/locations/us-east1/publishers/google/models/gemini-transcribe:generateContent",
    r#"{"candidates":[{"content":{"parts":[{"text":"hello"}]}}]}"#
)]
#[tokio::test]
async fn transcribes_with_language(
    #[case] model: &str,
    #[case] path: &'static str,
    #[case] reply: &'static str,
) {
    let fixture = Fixture {
        path,
        fragment: "fr-FR",
        reply,
    };
    let catalog = BundledCatalog::default().get();
    let audio = Audio {
        mint: &fixture,
        transport: &fixture,
        catalog: &catalog,
        target: target(),
        drop: DropParams::default(),
    };
    let upload = ProcessedAudioFile {
        file_content: b"clip".to_vec(),
        filename: "file.wav".to_owned(),
        content_type: "audio/wav".to_owned(),
    };
    let data = serde_json::from_str(r#"{"language":"fr"}"#).unwrap();
    let answer = audio
        .transcribe(model, &data, &upload, Duration::from_secs(8))
        .await
        .unwrap();
    let TranscriptionAnswer::Reply(output) = answer else {
        panic!("expected transcription");
    };
    assert_eq!(output.response.text.as_deref(), Some("hello"));
}

#[test]
fn refusal_keeps_status() {
    let error = AudioError::Operation(OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: 429,
            headers: HeaderMap::new(),
            body: b"quota".to_vec(),
        }),
    });
    let failure = error.exception();
    assert_eq!(failure.code, "429");
    assert_eq!(failure.error_type, "throttling_error");
    assert_eq!(failure.param, None);
}

#[test]
fn deployment_overrides_settings() {
    let (mut deployment, fixture, settings, catalog) = deployment_case();
    let audio = Audio::bind(&deployment, &settings, &fixture, &catalog, &fixture);
    assert_eq!(
        audio.target.api_base.as_deref(),
        Some("https://vertex.test")
    );
    assert_eq!(audio.target.location.as_deref(), Some("us-east1"));
    assert_eq!(audio.target.project.as_deref(), Some("deployment"));
    assert_eq!(
        audio
            .target
            .credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("trusted")
    );
    deployment.api_base.clear();
    deployment.vertex_project = None;
    let fallback = Audio::bind(&deployment, &settings, &fixture, &catalog, &fixture);
    assert!(fallback.target.api_base.is_none());
    assert_eq!(fallback.target.project.as_deref(), Some("fallback"));
}

#[rstest]
#[case::credentials("vertex_credentials", "configured")]
#[case::project("vertex_project", "demo-project")]
#[case::location("vertex_location", "us-east1")]
#[case::api_base("api_base", "https://vertex.test")]
fn handler_parameters(#[case] field: &str, #[case] expected: &str) {
    let params = target().handler_params().unwrap();
    assert_eq!(params.get(field).unwrap().as_str(), Some(expected));
    assert_eq!(params.len(), 4);
}
