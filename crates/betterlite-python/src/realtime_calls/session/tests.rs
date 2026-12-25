#![cfg(test)]

use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_config::sections::openai_realtime::DEFAULT_MAX_MESSAGE_SIZE_BYTES;
use betterlite_config::tls::Verification;
use secrecy::ExposeSecret;

use super::RealtimeSession;

// One session's wire: the environment it reads and the litellm_settings a Python user set
const CONFIGURED: &str = r#"{"environment":{"OPENAI_API_KEY":"sk-env","REALTIME_WEBSOCKET_MAX_MESSAGE_SIZE_BYTES":"1024","SSL_VERIFY":"false"},"litellm_settings":{"enable_azure_ad_token_refresh":true,"logged_real_time_event_types":["session.created"]}}"#;

#[test]
fn build_reads_the_sections_and_environment_of_one_session() {
    let session = RealtimeSession::build(CONFIGURED, None).unwrap();
    assert_eq!(session.max_message_size_bytes, 1024);
    assert_eq!(
        session.logged_event_types,
        LoggedEventTypes::Only(vec![String::from("session.created")])
    );
    assert!(session.refresh_enabled);
    assert_eq!(session.verification, Verification::Disabled);
    assert_eq!(
        session
            .connection
            .openai_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-env")
    );
}

#[test]
fn build_keeps_the_defaults_an_empty_environment_answers() {
    let session = RealtimeSession::build(r#"{"environment":{}}"#, None).unwrap();
    assert_eq!(
        session.max_message_size_bytes,
        DEFAULT_MAX_MESSAGE_SIZE_BYTES
    );
    assert_eq!(session.logged_event_types, LoggedEventTypes::Default);
    assert!(!session.refresh_enabled);
    assert_eq!(session.verification, Verification::Enabled);
    assert!(session.connection.openai_api_key.is_none());
}
