#![cfg(test)]

use std::sync::Mutex;

use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use uuid::Uuid;

use super::transcript_fields;
use crate::api::audio_routes::calls::ServedTranscription;
use crate::app::inference::router_calls::audio_executors::handoff::UploadHandoff;

#[test]
fn audio_executors_preserve_hidden_duration() {
    let slots = UploadHandoff {
        identify: Uuid::nil,
        entries: Mutex::default(),
    };
    let clip = ProcessedAudioFile {
        file_content: b"RIFF-wav".to_vec(),
        filename: "clip.wav".to_owned(),
        content_type: "audio/wav".to_owned(),
    };
    let held = slots
        .register(Some(clip), &JsonObject::new(), None)
        .unwrap();
    let transcript = r#"{"text":"heard","_hidden_params":{"audio_transcription_duration":4,"response_cost":900}}"#;
    let served = ServedTranscription {
        response: serde_json::from_str(transcript).unwrap(),
        additional_headers: AdditionalHeaders::new(),
        model_id: "heard".to_owned(),
        api_base: String::new(),
        cache_key: None,
    };
    let mut hidden = JsonObject::new();
    let body = transcript_fields(&served, &held.media, &mut hidden).unwrap();
    let expected: JsonObject =
        serde_json::from_str(r#"{"audio_transcription_duration":4}"#).unwrap();
    assert_eq!(hidden, expected);
    assert!(!body.contains_key("_hidden_params"));
}
