use std::sync::Arc;

use betterlite_context::resource_config_selection::realtime::RealtimeConfigTag;
use betterlite_core::api::realtime_contracts::config::BaseRealtimeConfig as _;
use betterlite_core::meta_muse_realtime::{MUSE_MODEL, MuseProtocolError};

use super::super::ProviderRealtimeConfigs;
use super::super::error::{MetaArmError, ProviderRealtimeError};
use super::support::{LIVE_MODEL, TRANSCRIBE_MODEL, environment, headers, settings};
use crate::api::realtime_websocket_session::RealtimeConfigs as _;

const META_SESSION: &str = r#"{"type":"session.update","session":{"type":"transcription","audio":{"input":{"format":{"type":"audio/pcm","rate":24000,"channels":1},"transcription":{"model":"muse-voice-transcribe-1.0","language":"es"}}}}}"#;
const APPEND: &str = r#"{"type":"input_audio_buffer.append","audio":"AAAAAA=="}"#;

#[test]
fn two_gemini_configs_share_no_state() {
    let configs = ProviderRealtimeConfigs::new(settings());
    let first = configs.provider_config(RealtimeConfigTag::Gemini);
    let second = configs.provider_config(RealtimeConfigTag::Gemini);
    assert!(
        !Arc::ptr_eq(&first, &second),
        "LiteLLM builds a new GeminiRealtimeConfig for every session"
    );
    let audio = "A".repeat(128_000);
    let append = format!(r#"{{"type":"input_audio_buffer.append","audio":"{audio}"}}"#);
    drop(
        first
            .transform_realtime_request(&append, LIVE_MODEL, None)
            .expect("the audio is accepted"),
    );
    assert!(
        first.session_close_usage(TRANSCRIBE_MODEL).is_some(),
        "the first config streamed the audio"
    );
    assert!(
        second.session_close_usage(TRANSCRIBE_MODEL).is_none(),
        "the second config never saw the first one's audio"
    );
}

#[test]
fn two_meta_configs_share_no_state() {
    let configs = ProviderRealtimeConfigs::new(settings());
    let first = configs.provider_config(RealtimeConfigTag::Meta);
    let second = configs.provider_config(RealtimeConfigTag::Meta);
    assert!(
        !Arc::ptr_eq(&first, &second),
        "LiteLLM builds a new MetaRealtimeConfig for every session"
    );
    let headers = headers();
    drop(
        first
            .validate_environment(&environment(MUSE_MODEL, Some("key"), &headers))
            .expect("the key is accepted"),
    );
    drop(
        second
            .validate_environment(&environment(MUSE_MODEL, Some("key"), &headers))
            .expect("the key is accepted"),
    );
    let handshake = first
        .transform_realtime_request(META_SESSION, MUSE_MODEL, None)
        .expect("the first handshake is built");
    assert_eq!(handshake.len(), 1);
    drop(
        first
            .transform_realtime_request(APPEND, MUSE_MODEL, None)
            .expect("the first config is configured"),
    );
    let refused = second
        .transform_realtime_request(APPEND, MUSE_MODEL, None)
        .expect_err("the second config never saw the handshake");
    assert!(matches!(
        refused,
        ProviderRealtimeError::Meta(MetaArmError::Protocol(
            MuseProtocolError::SessionNotConfigured
        ))
    ));
}
