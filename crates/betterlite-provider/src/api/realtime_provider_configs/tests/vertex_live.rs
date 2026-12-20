use std::sync::Arc;

use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_contracts::config::BaseRealtimeConfig as _;
use betterlite_core::api::realtime_contracts::transport::RealtimeMessage;
use betterlite_core::api::vertex_chirp::target::AccessTokenResolver;
use betterlite_core::api::vertex_realtime_factory::VertexLiveTarget;
use betterlite_models::decisions::Json as ContractJson;

use super::super::ProviderRealtimeConfigs;
use super::super::RealtimeProviderConfig;
use super::super::gemini::{GeminiLive, LiveSource};
use super::support::{
    FixedToken, LIVE_MODEL, LOCATION, PROJECT, catalog, environment, event_types, headers, secret,
    settings, transform_input,
};
use crate::api::realtime_websocket_session::{RealtimeConfigs as _, VertexConfigRequest};

const VERTEX_PATH: &str = "/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent";
const FUNCTION_REPLY: &str = r#"{"type":"conversation.item.create","item":{"type":"function_call_output","call_id":"call_1","output":"{}"}}"#;
const VERTEX_SETUP: &str = r#"{"setup":{"model":"projects/project/locations/us-central1/publishers/google/models/gemini-2.5-flash","generationConfig":{"responseModalities":["AUDIO"]},"realtimeInputConfig":{"automaticActivityDetection":{"disabled":false,"silenceDurationMs":800}},"inputAudioTranscription":{},"outputAudioTranscription":{}}}"#;

fn vertex() -> GeminiLive {
    GeminiLive::new(
        catalog(),
        SchemaSettings::default(),
        false,
        ApiLimits::default(),
        LiveSource::Vertex(VertexLiveTarget {
            model: LIVE_MODEL.to_owned(),
            project: PROJECT.to_owned(),
            region: LOCATION.to_owned(),
            access_token: secret("tok"),
        }),
    )
}

#[test]
fn vertex_live_builds_the_regional_url() {
    let url = vertex().get_complete_url(None, LIVE_MODEL, None);
    assert_eq!(
        url,
        format!("wss://us-central1-aiplatform.googleapis.com{VERTEX_PATH}")
    );
    let custom = vertex().get_complete_url(Some("https://vertex.example/"), LIVE_MODEL, None);
    assert_eq!(custom, format!("wss://vertex.example{VERTEX_PATH}"));
}

#[test]
fn vertex_live_adds_the_bearer_and_project_headers() {
    let headers = headers();
    let returned = vertex()
        .validate_environment(&environment(LIVE_MODEL, None, &headers))
        .expect("Vertex adds its own credentials");
    assert_eq!(
        returned.get("Authorization"),
        Some(&ContractJson::Text("Bearer tok".to_owned()))
    );
    assert_eq!(
        returned.get("x-goog-user-project"),
        Some(&ContractJson::Text(PROJECT.to_owned()))
    );
    assert_eq!(
        returned.get("x-caller"),
        Some(&ContractJson::Text("kept".to_owned()))
    );
}

#[test]
fn vertex_live_sends_its_own_setup() {
    let config = vertex();
    assert!(config.requires_session_configuration());
    let request = config
        .session_configuration_request(LIVE_MODEL)
        .expect("the Vertex setup is built");
    assert_eq!(request, VERTEX_SETUP);
}

#[test]
fn vertex_live_drops_the_function_response_id() {
    let frames = vertex()
        .transform_realtime_request(FUNCTION_REPLY, LIVE_MODEL, None)
        .expect("the tool reply is accepted");
    assert_eq!(
        frames,
        vec![RealtimeMessage::Text(
            r#"{"toolResponse":{"functionResponses":[{"response":{}}]}}"#.to_owned()
        )]
    );
    let studio = GeminiLive::new(
        catalog(),
        SchemaSettings::default(),
        true,
        ApiLimits::default(),
        LiveSource::Studio(Some(secret("env-key"))),
    );
    let kept = studio
        .transform_realtime_request(FUNCTION_REPLY, LIVE_MODEL, None)
        .expect("the tool reply is accepted");
    assert_eq!(
        kept,
        vec![RealtimeMessage::Text(
            r#"{"toolResponse":{"functionResponses":[{"response":{},"id":"call_1"}]}}"#.to_owned()
        )],
        "Google AI Studio keeps the id the Vertex backend rejects"
    );
}

#[test]
fn vertex_live_builds_the_regional_frame_events() {
    let config = vertex();
    let frame = RealtimeMessage::Text(
        r#"{"serverContent": {"outputTranscription": {"text": "hi"}}}"#.to_owned(),
    );
    let answer = config
        .transform_realtime_response(&frame, LIVE_MODEL, &transform_input())
        .expect("the transcription frame is known");
    assert_eq!(
        event_types(&answer.response),
        [
            "response.created",
            "response.output_item.added",
            "conversation.item.added",
            "response.content_part.added",
            "response.output_audio_transcript.delta",
        ]
    );
}

#[test]
fn the_live_config_takes_the_request_region_and_project() {
    let configs = ProviderRealtimeConfigs::new(settings());
    let token = secret("tok");
    let resolver: Arc<dyn AccessTokenResolver> = Arc::new(FixedToken);
    let config = configs
        .vertex_config(VertexConfigRequest {
            model: LIVE_MODEL,
            access_token: &token,
            resolve_access_token: &resolver,
            project: "request-project",
            location: Some(LOCATION),
        })
        .expect("the model runs on Vertex Live");
    assert!(matches!(
        config.as_ref(),
        RealtimeProviderConfig::VertexLive(_)
    ));
    assert_eq!(
        config.get_complete_url(None, LIVE_MODEL, None),
        format!("wss://us-central1-aiplatform.googleapis.com{VERTEX_PATH}")
    );
    let headers = headers();
    let returned = config
        .validate_environment(&environment(LIVE_MODEL, None, &headers))
        .expect("the request project is used");
    assert_eq!(
        returned.get("x-goog-user-project"),
        Some(&ContractJson::Text("request-project".to_owned()))
    );
    assert_eq!(
        returned.get("Authorization"),
        Some(&ContractJson::Text("Bearer tok".to_owned()))
    );
}

#[test]
fn the_live_config_falls_back_to_the_vertex_settings() {
    let configs = ProviderRealtimeConfigs::new(settings());
    let token = secret("tok");
    let resolver: Arc<dyn AccessTokenResolver> = Arc::new(FixedToken);
    let config = configs
        .vertex_config(VertexConfigRequest {
            model: LIVE_MODEL,
            access_token: &token,
            resolve_access_token: &resolver,
            project: "",
            location: None,
        })
        .expect("the model runs on Vertex Live");
    let headers = headers();
    let returned = config
        .validate_environment(&environment(LIVE_MODEL, None, &headers))
        .expect("the settings project is used");
    assert_eq!(
        returned.get("x-goog-user-project"),
        Some(&ContractJson::Text("setting-project".to_owned())),
        "an empty request project falls back to the Vertex settings"
    );
    assert_eq!(
        config.get_complete_url(None, LIVE_MODEL, None),
        format!("wss://us-central1-aiplatform.googleapis.com{VERTEX_PATH}"),
        "europe-west4 is not supported by the model, so its first supported region is used"
    );
}
