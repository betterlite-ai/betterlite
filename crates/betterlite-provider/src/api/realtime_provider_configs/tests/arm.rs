use std::sync::{Arc, PoisonError};

use betterlite_context::resource_config_selection::realtime::RealtimeConfigTag;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_contracts::config::BaseRealtimeConfig as _;
use betterlite_core::api::realtime_contracts::transport::RealtimeMessage;
use betterlite_core::api::vertex_chirp::target::AccessTokenResolver;
use betterlite_core::meta_muse_realtime::MUSE_MODEL;
use betterlite_models::decisions::Json as ContractJson;
use rstest::rstest;

use super::super::error::ProviderRealtimeError;
use super::super::meta::MetaArm;
use super::super::{ProviderRealtimeConfigs, RealtimeProviderConfig};
use super::support::{
    CHIRP_MODEL, CONFIGURE_COMMAND, FixedToken, LIVE_MODEL, LOCATION, PROJECT, TRANSCRIBE_MODEL,
    environment, event_types, field, headers, pacing_fakes, secret, settings, transform_input,
};
use crate::api::realtime_websocket_session::{RealtimeConfigs as _, VertexConfigRequest};

const STUDIO_BASE: &str = "wss://generativelanguage.googleapis.com";
const STUDIO_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const VERTEX_PATH: &str = "/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent";
const SESSION_UPDATE: &str =
    r#"{"type":"session.update","session":{"instructions":"be brief","modalities":["text"]}}"#;
const DEFERRED_SETUP: &str = r#"{"setup":{"model":"models/gemini-2.5-flash","generationConfig":{"responseModalities":["TEXT"]},"systemInstruction":{"role":"user","parts":[{"text":"be brief"}]},"inputAudioTranscription":{}}}"#;
const AUTOMATIC_SETUP: &str = r#"{"setup":{"model":"models/gemini-2.5-flash","generationConfig":{"responseModalities":["AUDIO"]},"inputAudioTranscription":{}}}"#;
const MODEL_TURN: &str = r#"{"serverContent": {"modelTurn": {"parts": [{"text": "hi"}]}}}"#;
const CHIRP_SESSION: &str = r#"{"type":"session.update","session":{"type":"transcription","audio":{"input":{"format":{"type":"audio/pcm","rate":24000,"channels":1},"transcription":{"model":"chirp_2","language":"en-US"}}}}}"#;
const META_SESSION: &str = r#"{"type":"session.update","session":{"type":"transcription","audio":{"input":{"format":{"type":"audio/pcm","rate":24000,"channels":1},"transcription":{"model":"muse-voice-transcribe-1.0","language":"es"}}}}}"#;
const META_HANDSHAKE: &str = r#"{"authorization":{"accessToken":"Bearer test-key"},"audioEncoding":"PCM_24KHZ","model":"muse-voice-transcribe-1.0","mode":"ENDPOINTING","partialMode":"CUMULATIVE","emitAudioProgress":true,"languageBias":["Spanish"]}"#;
const TRANSCRIPT_USAGE: &str = r#"{"type":"tokens","input_tokens":50,"output_tokens":6,"total_tokens":56,"input_token_details":{"text_tokens":0,"audio_tokens":50}}"#;

struct Arms {
    gemini: Arc<RealtimeProviderConfig>,
    vertex: Arc<RealtimeProviderConfig>,
    chirp: Arc<RealtimeProviderConfig>,
    meta: Arc<RealtimeProviderConfig>,
}

fn arms(defer_setup: bool) -> Arms {
    let mut provider_settings = settings();
    provider_settings.defer_setup = defer_setup;
    let (_recorder, backends) = super::support::chirp_backends();
    let configs = ProviderRealtimeConfigs {
        settings: provider_settings,
        chirps: backends,
    };
    let token = secret("tok");
    let resolver: Arc<dyn AccessTokenResolver> = Arc::new(FixedToken);
    let live = configs
        .vertex_config(VertexConfigRequest {
            model: LIVE_MODEL,
            access_token: &token,
            resolve_access_token: &resolver,
            project: PROJECT,
            location: Some(LOCATION),
        })
        .expect("the live model builds a Vertex Live config");
    let chirp = configs
        .vertex_config(VertexConfigRequest {
            model: CHIRP_MODEL,
            access_token: &token,
            resolve_access_token: &resolver,
            project: PROJECT,
            location: Some(LOCATION),
        })
        .expect("the chirp model builds a Chirp config");
    Arms {
        gemini: configs.provider_config(RealtimeConfigTag::Gemini),
        vertex: live,
        chirp,
        meta: configs.provider_config(RealtimeConfigTag::Meta),
    }
}

#[test]
fn every_arm_answers_with_its_own_url() {
    let arms = arms(true);
    assert_eq!(
        arms.gemini.get_complete_url(None, LIVE_MODEL, None),
        format!("{STUDIO_BASE}{STUDIO_PATH}?key=env-key")
    );
    assert_eq!(
        arms.vertex.get_complete_url(None, LIVE_MODEL, None),
        format!("wss://us-central1-aiplatform.googleapis.com{VERTEX_PATH}")
    );
    assert_eq!(
        arms.chirp.get_complete_url(None, CHIRP_MODEL, None),
        "us-central1-speech.googleapis.com"
    );
    assert_eq!(
        arms.meta.get_complete_url(None, MUSE_MODEL, None),
        "wss://api.meta.ai/v1/asr/realtime"
    );
}

#[test]
fn every_arm_reads_its_own_environment() {
    let arms = arms(true);
    let caller_headers = headers();
    let gemini = arms
        .gemini
        .validate_environment(&environment(LIVE_MODEL, None, &caller_headers))
        .expect("the Studio environment key is used");
    assert_eq!(gemini, caller_headers);
    let vertex = arms
        .vertex
        .validate_environment(&environment(LIVE_MODEL, None, &caller_headers))
        .expect("the Vertex token is added");
    assert_eq!(
        vertex.get("Authorization"),
        Some(&ContractJson::Text("Bearer tok".to_owned()))
    );
    assert_eq!(
        vertex.get("x-goog-user-project"),
        Some(&ContractJson::Text(PROJECT.to_owned()))
    );
    let chirp = arms
        .chirp
        .validate_environment(&environment(CHIRP_MODEL, None, &caller_headers))
        .expect("Chirp keeps the caller's headers");
    assert_eq!(chirp, caller_headers);
    let meta = arms
        .meta
        .validate_environment(&environment(MUSE_MODEL, Some("test-key"), &caller_headers))
        .expect("the Meta key is accepted");
    assert_eq!(meta, caller_headers);
}

#[test]
fn the_deferred_setup_switch_reaches_the_live_arms() {
    let deferred = arms(true);
    assert!(!deferred.gemini.requires_session_configuration());
    assert_eq!(
        deferred.gemini.session_configuration_request(LIVE_MODEL),
        None
    );
    assert!(!deferred.vertex.requires_session_configuration());
    let vertex_setup = deferred
        .vertex
        .session_configuration_request(LIVE_MODEL)
        .expect("Vertex still builds its setup");
    assert!(
        vertex_setup.contains(
            r#""model":"projects/project/locations/us-central1/publishers/google/models/gemini-2.5-flash""#
        ),
        "{vertex_setup}"
    );
    assert!(!deferred.chirp.requires_session_configuration());
    assert_eq!(
        deferred.chirp.session_configuration_request(CHIRP_MODEL),
        None
    );
    assert!(!deferred.meta.requires_session_configuration());
    assert_eq!(
        deferred.meta.session_configuration_request(MUSE_MODEL),
        None
    );
}

#[test]
fn the_automatic_setup_goes_out_when_the_deferral_is_off() {
    let automatic = arms(false);
    assert!(automatic.gemini.requires_session_configuration());
    assert_eq!(
        automatic
            .gemini
            .session_configuration_request(LIVE_MODEL)
            .as_deref(),
        Some(AUTOMATIC_SETUP)
    );
    assert!(automatic.vertex.requires_session_configuration());
    assert!(
        automatic
            .vertex
            .session_configuration_request(LIVE_MODEL)
            .is_some()
    );
    assert!(!automatic.chirp.requires_session_configuration());
    assert!(!automatic.meta.requires_session_configuration());
}

#[test]
fn every_arm_recognizes_its_own_setup_message() {
    let arms = arms(true);
    let live_setup = serde_json::from_str(r#"{"setup":{}}"#).expect("the setup JSON parses");
    let chirp_setup =
        serde_json::from_str(r#"{"kind":"configure"}"#).expect("the Chirp setup parses");
    let meta_setup = serde_json::from_str(r#"{"authorization":{"accessToken":"x"}}"#)
        .expect("the Meta setup parses");
    assert!(arms.gemini.is_setup_message(&live_setup));
    assert!(arms.vertex.is_setup_message(&live_setup));
    assert!(arms.chirp.is_setup_message(&chirp_setup));
    assert!(arms.meta.is_setup_message(&meta_setup));
    assert!(
        !arms.chirp.is_setup_message(&live_setup),
        "Chirp's setup carries a configure kind, not a Gemini setup field"
    );
    assert!(!arms.gemini.is_setup_message(&chirp_setup));
    let content = serde_json::from_str(r#"{"realtimeInput":{}}"#).expect("the content JSON parses");
    assert!(arms.gemini.is_content_message(&content));
    assert!(arms.vertex.is_content_message(&content));
    assert!(!arms.chirp.is_content_message(&content));
    assert!(!arms.meta.is_content_message(&content));
}

#[test]
fn the_live_arms_turn_the_client_update_into_their_setup() {
    let arms = arms(true);
    assert_eq!(
        arms.gemini
            .transform_realtime_request(SESSION_UPDATE, LIVE_MODEL, None)
            .expect("the Studio session update is accepted"),
        vec![RealtimeMessage::Text(DEFERRED_SETUP.to_owned())]
    );
    let vertex = arms
        .vertex
        .transform_realtime_request(SESSION_UPDATE, LIVE_MODEL, None)
        .expect("the Vertex session update is accepted");
    assert_eq!(vertex.len(), 1);
    let RealtimeMessage::Text(setup) = &vertex[0] else {
        panic!("the Vertex setup is a text frame");
    };
    assert!(setup.starts_with(r#"{"setup":"#), "{setup}");
    assert!(
        setup.contains(
            r#""model":"projects/project/locations/us-central1/publishers/google/models/gemini-2.5-flash""#
        ),
        "{setup}"
    );
}

#[test]
fn the_chirp_and_meta_arms_read_their_own_commands() {
    let arms = arms(true);
    let chirp = arms
        .chirp
        .transform_realtime_request(CHIRP_SESSION, CHIRP_MODEL, None)
        .expect("the Chirp session update is accepted");
    assert_eq!(
        chirp,
        vec![RealtimeMessage::Text(CONFIGURE_COMMAND.to_owned())]
    );
    let caller_headers = headers();
    drop(
        arms.meta
            .validate_environment(&environment(MUSE_MODEL, Some("test-key"), &caller_headers))
            .expect("the key is accepted"),
    );
    assert_eq!(
        arms.meta
            .transform_realtime_request(META_SESSION, MUSE_MODEL, None)
            .expect("the Meta handshake is built"),
        vec![RealtimeMessage::Text(META_HANDSHAKE.to_owned())]
    );
}

#[test]
fn every_arm_refuses_what_it_cannot_read() {
    let arms = arms(true);
    let gemini = arms
        .gemini
        .transform_realtime_request("not json", LIVE_MODEL, None)
        .expect_err("the Studio arm refuses unreadable JSON");
    assert!(matches!(gemini, ProviderRealtimeError::Gemini(_)));
    let vertex = arms
        .vertex
        .transform_realtime_request("not json", LIVE_MODEL, None)
        .expect_err("the Vertex arm refuses unreadable JSON");
    assert!(matches!(vertex, ProviderRealtimeError::Gemini(_)));
    let chirp = arms
        .chirp
        .transform_realtime_request("not json", CHIRP_MODEL, None)
        .expect_err("the Chirp arm refuses unreadable JSON");
    assert!(matches!(chirp, ProviderRealtimeError::Chirp(_)));
    let meta = arms
        .meta
        .transform_realtime_request("not json", MUSE_MODEL, None)
        .expect_err("the Meta arm refuses unreadable JSON");
    assert!(matches!(meta, ProviderRealtimeError::Meta(_)));
}

#[test]
fn the_live_arms_transform_the_model_turn_into_the_same_events() {
    let arms = arms(true);
    let turn = RealtimeMessage::Text(MODEL_TURN.to_owned());
    let gemini = arms
        .gemini
        .transform_realtime_response(&turn, LIVE_MODEL, &transform_input())
        .expect("the Studio turn is known");
    assert_eq!(
        event_types(&gemini.response),
        [
            "response.created",
            "response.output_item.added",
            "conversation.item.added",
            "response.content_part.added",
            "response.output_text.delta",
        ]
    );
    let vertex = arms
        .vertex
        .transform_realtime_response(&turn, LIVE_MODEL, &transform_input())
        .expect("the Vertex turn is known");
    assert_eq!(event_types(&vertex.response), event_types(&gemini.response));
}

#[test]
fn the_meta_arm_transforms_its_speech_frames() {
    let arms = arms(true);
    let spoken = RealtimeMessage::Text(r#"{"type":"speechStart","turnId":"turn-1"}"#.to_owned());
    let meta = arms
        .meta
        .transform_realtime_response(&spoken, MUSE_MODEL, &transform_input())
        .expect("the Meta frame is known");
    assert_eq!(
        event_types(&meta.response),
        ["input_audio_buffer.speech_started"]
    );
}

#[test]
fn the_chirp_arm_bills_the_discarded_turn_on_close() {
    let arms = arms(true);
    let discarded =
        RealtimeMessage::Text(r#"{"kind":"turn_discarded","billed_seconds":1.5}"#.to_owned());
    let chirp = arms
        .chirp
        .transform_realtime_response(&discarded, CHIRP_MODEL, &transform_input())
        .expect("the Chirp frame is known");
    assert!(event_types(&chirp.response).is_empty());
    let usage = arms
        .chirp
        .session_close_usage(CHIRP_MODEL)
        .expect("the discarded turn is billed");
    assert_eq!(
        serde_json::to_string(&usage).expect("the usage serializes"),
        r#"{"type":"duration","seconds":1.5}"#
    );
}

#[derive(Clone, Copy)]
enum CreatedArm {
    Gemini,
    Vertex,
    Chirp,
    Meta,
}

#[rstest]
#[case::gemini(CreatedArm::Gemini, LIVE_MODEL, "sess-gemini")]
#[case::vertex(CreatedArm::Vertex, LIVE_MODEL, "sess-vertex")]
#[case::chirp(CreatedArm::Chirp, CHIRP_MODEL, "sess-chirp")]
#[case::meta(CreatedArm::Meta, MUSE_MODEL, "sess-meta")]
fn every_arm_builds_its_own_created_event(
    #[case] arm: CreatedArm,
    #[case] model: &str,
    #[case] session_id: &str,
) {
    let arms = arms(true);
    let config = match arm {
        CreatedArm::Gemini => &arms.gemini,
        CreatedArm::Vertex => &arms.vertex,
        CreatedArm::Chirp => &arms.chirp,
        CreatedArm::Meta => &arms.meta,
    };
    let event = config
        .session_created_event(model, session_id, None)
        .expect("the created event is built");
    assert_eq!(
        field(&event, "type"),
        &ContractJson::Text("session.created".to_owned()),
        "{session_id}"
    );
    assert_eq!(
        field(field(&event, "session"), "id"),
        &ContractJson::Text(session_id.to_owned())
    );
}

#[test]
fn the_live_arms_bill_the_streamed_transcript() {
    let arms = arms(true);
    let audio = "A".repeat(128_000);
    let append = format!(r#"{{"type":"input_audio_buffer.append","audio":"{audio}"}}"#);
    drop(
        arms.gemini
            .transform_realtime_request(&append, TRANSCRIBE_MODEL, None)
            .expect("the Studio audio is accepted"),
    );
    let usage = arms
        .gemini
        .session_close_usage(TRANSCRIBE_MODEL)
        .expect("the Studio transcript is billed");
    assert_eq!(
        serde_json::to_string(&usage).expect("the usage serializes"),
        TRANSCRIPT_USAGE
    );
    drop(
        arms.vertex
            .transform_realtime_request(&append, TRANSCRIBE_MODEL, None)
            .expect("the Vertex audio is accepted"),
    );
    assert!(
        arms.vertex.session_close_usage(TRANSCRIBE_MODEL).is_some(),
        "the Vertex transcript is billed"
    );
}

#[tokio::test]
async fn only_the_chirp_arm_opens_a_backend() {
    let arms = arms(true);
    let caller_headers = headers();
    assert!(
        arms.gemini
            .open_backend("wss://example.invalid", &caller_headers)
            .await
            .expect("the arm opens nothing")
            .is_none(),
        "the relay dials the Live and Meta arms itself"
    );
    assert!(
        arms.vertex
            .open_backend("wss://example.invalid", &caller_headers)
            .await
            .expect("the arm opens nothing")
            .is_none(),
        "the relay dials the Live and Meta arms itself"
    );
    assert!(
        arms.meta
            .open_backend("wss://example.invalid", &caller_headers)
            .await
            .expect("the arm opens nothing")
            .is_none(),
        "the relay dials the Live and Meta arms itself"
    );
    drop(
        arms.chirp
            .open_backend("us-central1-speech.googleapis.com", &caller_headers)
            .await
            .expect("the Chirp backend opens")
            .expect("Chirp opens its own backend"),
    );
}

#[tokio::test]
async fn the_meta_arm_paces_through_its_sleep() {
    let (clock, sleep, delays) = pacing_fakes(&[1_000.0_f64, 1_000.0_f64]);
    let config =
        RealtimeProviderConfig::Meta(Box::new(MetaArm::over(clock, sleep, ApiLimits::default())));
    let caller_headers = headers();
    drop(
        config
            .validate_environment(&environment(MUSE_MODEL, Some("test-key"), &caller_headers))
            .expect("the key is accepted"),
    );
    assert_eq!(
        config
            .transform_realtime_request(META_SESSION, MUSE_MODEL, None)
            .expect("the handshake is built"),
        vec![RealtimeMessage::Text(META_HANDSHAKE.to_owned())]
    );
    config.pace_backend_send(&[0_u8; 12_000]).await;
    config.pace_backend_send(&[0_u8; 12_000]).await;
    assert_eq!(
        *delays.lock().unwrap_or_else(PoisonError::into_inner),
        vec![0.25_f64]
    );
}
