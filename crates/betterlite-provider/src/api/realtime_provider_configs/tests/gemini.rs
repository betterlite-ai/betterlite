use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_contracts::config::BaseRealtimeConfig as _;
use betterlite_core::api::realtime_contracts::transport::RealtimeMessage;
use betterlite_models::decisions::Json as ContractJson;
use betterlite_vertex::gemini_live_setup::error::LiveSetupError;
use rstest::rstest;
use serde_json::Number;

use super::super::error::GeminiLiveError;
use super::super::gemini::{GeminiLive, LiveSource};
use super::support::{
    ENVIRONMENT_KEY, LIVE_MODEL, TRANSCRIBE_MODEL, catalog, environment, event_types, events,
    field, headers, secret, transform_input,
};

const SESSION_UPDATE: &str =
    r#"{"type":"session.update","session":{"instructions":"be brief","modalities":["text"]}}"#;
const DEFERRED_SETUP: &str = r#"{"setup":{"model":"models/gemini-2.5-flash","generationConfig":{"responseModalities":["TEXT"]},"systemInstruction":{"role":"user","parts":[{"text":"be brief"}]},"inputAudioTranscription":{}}}"#;
const AUTOMATIC_SETUP: &str = r#"{"setup":{"model":"models/gemini-2.5-flash","generationConfig":{"responseModalities":["AUDIO"]},"inputAudioTranscription":{}}}"#;
const MODEL_TURN: &str = r#"{"serverContent": {"modelTurn": {"parts": [{"text": "hi"}]}}}"#;
const TOOL_TURN: &str = r#"{"toolCall": {"functionCalls": [{"name": "lookup", "args": {"city": "Paris"}}]}, "serverContent": {"turnComplete": true}, "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5, "totalTokenCount": 15}}"#;
const STUDIO_BASE: &str = "wss://generativelanguage.googleapis.com";
const STUDIO_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

fn studio(defer_setup: bool) -> GeminiLive {
    GeminiLive::new(
        catalog(),
        SchemaSettings::default(),
        defer_setup,
        ApiLimits::default(),
        LiveSource::Studio(Some(secret(ENVIRONMENT_KEY))),
    )
}

#[test]
fn a_session_update_becomes_the_deferred_setup() {
    let config = studio(true);
    let frames = config
        .transform_realtime_request(SESSION_UPDATE, LIVE_MODEL, None)
        .expect("the session update is accepted");
    assert_eq!(
        frames,
        vec![RealtimeMessage::Text(DEFERRED_SETUP.to_owned())]
    );
}

#[test]
fn the_automatic_setup_goes_out_before_the_client_frames() {
    let config = studio(false);
    assert!(config.requires_session_configuration());
    let request = config
        .session_configuration_request(LIVE_MODEL)
        .expect("the automatic setup is built");
    assert_eq!(request, AUTOMATIC_SETUP);
    let dropped = config
        .transform_realtime_request(SESSION_UPDATE, LIVE_MODEL, Some(&request))
        .expect("a later session update is ignored");
    assert!(
        dropped.is_empty(),
        "Gemini rejects a second setup message, so the client's session.update is dropped"
    );
    assert!(!studio(true).requires_session_configuration());
    assert_eq!(studio(true).session_configuration_request(LIVE_MODEL), None);
}

#[test]
fn a_model_turn_becomes_the_response_events_in_order() {
    let config = studio(true);
    let frame = RealtimeMessage::Text(MODEL_TURN.to_owned());
    let answer = config
        .transform_realtime_response(&frame, LIVE_MODEL, &transform_input())
        .expect("the model turn is known");
    assert_eq!(
        event_types(&answer.response),
        [
            "response.created",
            "response.output_item.added",
            "conversation.item.added",
            "response.content_part.added",
            "response.output_text.delta",
        ]
    );
    assert!(answer.current_response_id.is_some());
    assert!(answer.current_output_item_id.is_some());
}

#[test]
fn a_tool_call_turn_reports_its_usage() {
    let config = studio(true);
    let frame = RealtimeMessage::Text(TOOL_TURN.to_owned());
    let answer = config
        .transform_realtime_response(&frame, LIVE_MODEL, &transform_input())
        .expect("the tool turn is known");
    assert_eq!(
        event_types(&answer.response),
        [
            "response.created",
            "response.output_item.added",
            "conversation.item.added",
            "response.function_call_arguments.delta",
            "response.function_call_arguments.done",
            "response.output_item.done",
            "response.done",
            "response.done",
        ]
    );
    let done = field(&events(&answer.response)[6], "response");
    assert_eq!(
        field(field(done, "usage"), "total_tokens"),
        &ContractJson::Number(Number::from(15_i32))
    );
}

#[test]
fn the_studio_url_carries_the_call_key() {
    let url = studio(false).get_complete_url(None, LIVE_MODEL, Some("call-key"));
    assert_eq!(url, format!("{STUDIO_BASE}{STUDIO_PATH}?key=call-key"));
}

#[test]
fn the_studio_url_carries_the_environment_key() {
    let url = studio(false).get_complete_url(None, LIVE_MODEL, None);
    assert_eq!(
        url,
        format!("{STUDIO_BASE}{STUDIO_PATH}?key={ENVIRONMENT_KEY}")
    );
    let custom = studio(false).get_complete_url(Some("https://live.example"), LIVE_MODEL, None);
    assert_eq!(
        custom,
        format!("wss://live.example{STUDIO_PATH}?key={ENVIRONMENT_KEY}")
    );
}

#[test]
fn a_missing_studio_key_fails_before_the_dial() {
    let config = GeminiLive::new(
        catalog(),
        SchemaSettings::default(),
        false,
        ApiLimits::default(),
        LiveSource::Studio(None),
    );
    let headers = headers();
    let error = config
        .validate_environment(&environment(LIVE_MODEL, None, &headers))
        .expect_err("no key anywhere is refused");
    assert!(matches!(
        error,
        GeminiLiveError::Setup(LiveSetupError::MissingApiKey)
    ));
    assert_eq!(
        error.to_string(),
        "api_key is required for Gemini API calls"
    );
    assert_eq!(
        config.get_complete_url(None, LIVE_MODEL, None),
        "",
        "a URL without a key is never dialed"
    );
}

#[test]
fn a_call_key_or_an_environment_key_satisfies_the_studio_arm() {
    let headers = headers();
    let without_key = GeminiLive::new(
        catalog(),
        SchemaSettings::default(),
        false,
        ApiLimits::default(),
        LiveSource::Studio(None),
    );
    drop(
        without_key
            .validate_environment(&environment(LIVE_MODEL, Some("call-key"), &headers))
            .expect("the call's key satisfies the arm"),
    );
    let environment_key = GeminiLive::new(
        catalog(),
        SchemaSettings::default(),
        false,
        ApiLimits::default(),
        LiveSource::Studio(Some(secret(ENVIRONMENT_KEY))),
    );
    drop(
        environment_key
            .validate_environment(&environment(LIVE_MODEL, None, &headers))
            .expect("the environment key satisfies the arm"),
    );
}

#[test]
fn the_environment_headers_come_back_unchanged() {
    let headers = headers();
    let returned = studio(false)
        .validate_environment(&environment(LIVE_MODEL, Some("call-key"), &headers))
        .expect("the headers are accepted");
    assert_eq!(returned, headers);
}

#[test]
fn the_transcript_estimate_is_billed_on_close() {
    let config = studio(true);
    let audio = "A".repeat(128_000);
    let append = format!(r#"{{"type":"input_audio_buffer.append","audio":"{audio}"}}"#);
    let frames = config
        .transform_realtime_request(&append, LIVE_MODEL, None)
        .expect("the audio is accepted");
    assert_eq!(frames.len(), 1);
    let usage = config
        .session_close_usage(TRANSCRIBE_MODEL)
        .expect("the streamed audio is billed");
    assert_eq!(
        serde_json::to_string(&usage).expect("the usage serializes"),
        r#"{"type":"tokens","input_tokens":50,"output_tokens":6,"total_tokens":56,"input_token_details":{"text_tokens":0,"audio_tokens":50}}"#
    );
    assert!(
        config.session_close_usage(TRANSCRIBE_MODEL).is_none(),
        "the estimate is billed once"
    );
}

#[test]
fn a_realtime_model_reports_no_transcript_usage() {
    let config = studio(true);
    let audio = "A".repeat(128_000);
    let append = format!(r#"{{"type":"input_audio_buffer.append","audio":"{audio}"}}"#);
    drop(
        config
            .transform_realtime_request(&append, LIVE_MODEL, None)
            .expect("the audio is accepted"),
    );
    assert!(config.session_close_usage(LIVE_MODEL).is_none());
}

#[test]
fn the_session_created_event_carries_the_trace_id() {
    let config = studio(true);
    let event = config
        .session_created_event(LIVE_MODEL, "session-log", None)
        .expect("the session.created event is built");
    assert_eq!(
        field(&event, "type"),
        &ContractJson::Text("session.created".to_owned())
    );
    assert_eq!(
        field(field(&event, "session"), "id"),
        &ContractJson::Text("session-log".to_owned())
    );
    assert_eq!(
        field(field(&event, "session"), "modalities"),
        &ContractJson::List(vec![ContractJson::Text("audio".to_owned())])
    );
    let frame = RealtimeMessage::Text(r#"{"setupComplete": {}}"#.to_owned());
    let answer = config
        .transform_realtime_response(&frame, LIVE_MODEL, &transform_input())
        .expect("the setup is complete");
    let created = &events(&answer.response)[0];
    assert_eq!(
        field(field(created, "session"), "id"),
        &ContractJson::Text("session-log".to_owned()),
        "the frames report the id the relay handed over"
    );
}

#[test]
fn the_setup_and_content_messages_are_recognized() {
    let config = studio(true);
    let setup = serde_json::from_str(r#"{"setup":{}}"#).expect("setup JSON");
    assert!(config.is_setup_message(&setup));
    let content = serde_json::from_str(r#"{"realtimeInput":{}}"#).expect("content JSON");
    assert!(!config.is_setup_message(&content));
    assert!(!config.is_setup_message(&ContractJson::Null));
    assert!(config.is_content_message(&content));
    let other = serde_json::from_str(r#"{"serverContent":{}}"#).expect("frame JSON");
    assert!(!config.is_content_message(&other));
    assert!(!config.is_content_message(&ContractJson::Text("realtimeInput".to_owned())));
}

#[rstest]
#[case::realtime_input(r#"{"realtimeInput":{}}"#)]
#[case::client_content(r#"{"clientContent":{}}"#)]
#[case::tool_response(r#"{"toolResponse":{}}"#)]
#[case::setup_and_client_content(r#"{"setup":{}, "clientContent":{}}"#)]
fn the_content_messages_are_recognized(#[case] source: &str) {
    let config = studio(true);
    let message = serde_json::from_str(source).expect("content JSON");
    assert!(config.is_content_message(&message), "{source}");
}
