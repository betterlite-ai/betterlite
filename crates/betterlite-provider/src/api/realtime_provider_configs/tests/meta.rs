use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_contracts::config::BaseRealtimeConfig as _;
use betterlite_core::api::realtime_contracts::transport::RealtimeMessage;
use betterlite_core::meta_muse_realtime::{MUSE_MODEL, MuseProtocolError};
use betterlite_models::decisions::Json as ContractJson;

use super::super::error::MetaArmError;
use super::super::meta::MetaArm;
use super::support::{environment, event_types, field, headers, pacing_fakes, transform_input};

const SESSION: &str = r#"{"type":"session.update","session":{"type":"transcription","audio":{"input":{"format":{"type":"audio/pcm","rate":24000,"channels":1},"transcription":{"model":"muse-voice-transcribe-1.0","language":"es"}}}}}"#;
const HANDSHAKE: &str = r#"{"authorization":{"accessToken":"Bearer test-key"},"audioEncoding":"PCM_24KHZ","model":"muse-voice-transcribe-1.0","mode":"ENDPOINTING","partialMode":"CUMULATIVE","emitAudioProgress":true,"languageBias":["Spanish"]}"#;

fn arm(ticks: &[f64]) -> (MetaArm, Arc<Mutex<Vec<f64>>>) {
    let (clock, sleep, delays) = pacing_fakes(ticks);
    let arm = MetaArm::over(clock, sleep, ApiLimits::default());
    (arm, delays)
}

fn configured(ticks: &[f64]) -> (MetaArm, Arc<Mutex<Vec<f64>>>) {
    let (arm, delays) = arm(ticks);
    let headers = headers();
    drop(
        arm.validate_environment(&environment(MUSE_MODEL, Some("test-key"), &headers))
            .expect("the key is accepted"),
    );
    let frames = arm
        .transform_realtime_request(SESSION, MUSE_MODEL, None)
        .expect("the handshake is built");
    assert_eq!(frames, vec![RealtimeMessage::Text(HANDSHAKE.to_owned())]);
    (arm, delays)
}

#[tokio::test]
async fn meta_paces_two_audio_packets_through_the_sleep() {
    let (arm, delays) = configured(&[1_000.0_f64, 1_000.0_f64]);
    arm.pace_backend_send(&[0_u8; 12_000]).await;
    arm.pace_backend_send(&[0_u8; 12_000]).await;
    assert_eq!(
        *delays.lock().unwrap_or_else(PoisonError::into_inner),
        vec![0.25_f64],
        "the second packet waits until the first one's playback time is over"
    );
}

#[test]
fn meta_reports_the_unbilled_usage_on_close() {
    let (arm, _delays) = configured(&[]);
    let frame =
        RealtimeMessage::Text(r#"{"type":"audioProgress","audioProcessedMs":2000}"#.to_owned());
    drop(
        arm.transform_realtime_response(&frame, MUSE_MODEL, &transform_input())
            .expect("the progress frame is known"),
    );
    let usage = arm
        .session_close_usage(MUSE_MODEL)
        .expect("the unbilled audio is reported");
    assert_eq!(
        serde_json::to_string(&usage).expect("the usage serializes"),
        r#"{"type":"duration","seconds":2.0}"#
    );
    assert!(arm.session_close_usage(MUSE_MODEL).is_none());
}

#[test]
fn meta_builds_the_url_and_the_created_event() {
    let (arm, _delays) = configured(&[]);
    assert_eq!(
        arm.get_complete_url(None, MUSE_MODEL, None),
        "wss://api.meta.ai/v1/asr/realtime"
    );
    assert_eq!(
        arm.get_complete_url(Some("https://proxy.example/v1/audio"), MUSE_MODEL, None),
        "wss://proxy.example/v1/asr/realtime"
    );
    assert_eq!(
        arm.get_complete_url(Some("ftp://nope"), MUSE_MODEL, None),
        "",
        "a URL the backend cannot dial is never handed on"
    );
    let event = arm
        .session_created_event(MUSE_MODEL, "session-42", None)
        .expect("the created event is built");
    assert_eq!(
        field(&event, "type"),
        &ContractJson::Text("session.created".to_owned())
    );
    assert_eq!(
        field(field(&event, "session"), "id"),
        &ContractJson::Text("session-42".to_owned())
    );
    assert_eq!(
        field(field(&event, "session"), "object"),
        &ContractJson::Text("realtime.transcription_session".to_owned())
    );
}

#[test]
fn meta_transforms_provider_frames() {
    let (arm, _delays) = configured(&[]);
    let frame = RealtimeMessage::Text(r#"{"type":"speechStart","turnId":"turn-1"}"#.to_owned());
    let answer = arm
        .transform_realtime_response(&frame, MUSE_MODEL, &transform_input())
        .expect("the provider frame is known");
    assert_eq!(
        event_types(&answer.response),
        ["input_audio_buffer.speech_started"]
    );
    let created = RealtimeMessage::Text(r#"{"sessionId":"provider-7"}"#.to_owned());
    let created_answer = arm
        .transform_realtime_response(&created, MUSE_MODEL, &transform_input())
        .expect("the handshake answer is known");
    assert_eq!(
        field(field(&created_answer.response, "session"), "id"),
        &ContractJson::Text("provider-7".to_owned())
    );
}

#[test]
fn meta_rejects_another_model_before_the_dial() {
    let (arm, _delays) = arm(&[]);
    let headers = headers();
    let rejected = arm
        .validate_environment(&environment(
            "muse-voice-transcribe-2.0",
            Some("key"),
            &headers,
        ))
        .expect_err("another model is refused");
    assert!(matches!(
        rejected,
        MetaArmError::Protocol(MuseProtocolError::ModelRejected { .. })
    ));
    assert_eq!(
        rejected.to_string(),
        "Unsupported Meta realtime model: muse-voice-transcribe-2.0"
    );
    let missing = arm
        .validate_environment(&environment(MUSE_MODEL, None, &headers))
        .expect_err("no key is refused");
    assert_eq!(
        missing.to_string(),
        "api_key is required for Meta API calls"
    );
    assert_eq!(
        arm.get_complete_url(None, "muse-voice-transcribe-2.0", None),
        "",
        "a rejected model never reaches a dial"
    );
}

#[test]
fn meta_refuses_audio_before_the_handshake() {
    let (arm, _delays) = arm(&[]);
    let error = arm
        .transform_realtime_request(
            r#"{"type":"input_audio_buffer.append","audio":"AAAA"}"#,
            MUSE_MODEL,
            None,
        )
        .expect_err("the handshake must come first");
    assert!(matches!(
        error,
        MetaArmError::Protocol(MuseProtocolError::SessionNotConfigured)
    ));
}

#[test]
fn meta_recognizes_the_authorization_setup() {
    let (arm, _delays) = configured(&[]);
    let setup = serde_json::from_str(r#"{"authorization":{"accessToken":"x"}}"#)
        .expect("the setup JSON parses");
    assert!(arm.is_setup_message(&setup));
    let plain =
        serde_json::from_str(r#"{"type":"session.update"}"#).expect("the client JSON parses");
    assert!(!arm.is_setup_message(&plain));
    assert!(!arm.is_content_message(&plain));
}

#[tokio::test]
async fn meta_swallows_the_pacing_refusal_before_the_handshake() {
    let (arm, delays) = arm(&[5.0_f64]);
    arm.pace_backend_send(&[0_u8; 4_800]).await;
    assert!(
        delays
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty(),
        "the refused packet is not paced"
    );
}
