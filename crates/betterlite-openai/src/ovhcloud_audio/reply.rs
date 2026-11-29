use betterlite_models::utf8_text::decode_replacing_invalid;
use serde_json::{Map, Value};

use crate::api::transcription_contract::TranscriptionResponse;
use crate::openai_base_config::{Headers, Object};
use crate::ovhcloud_chat::error::OvhCloudError;

// LiteLLM keeps the whole reply body as hidden params beside the response it builds from it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcription {
    pub response: TranscriptionResponse,
    pub hidden: Object,
}

// LiteLLM reads text, else transcript, else the empty string; a present but empty string falls through as falsy does
fn first_text(fields: &Map<String, Value>) -> String {
    for name in ["text", "transcript"] {
        let text = fields.get(name).and_then(Value::as_str);
        if let Some(found) = text.filter(|found| !found.is_empty()) {
            return found.to_owned();
        }
    }
    String::new()
}

// seconds wins when the key is present and not null, even when it is zero; the value lands on duration in the kept body
pub(super) fn normalized_duration(fields: &Map<String, Value>) -> Option<Value> {
    match fields.get("seconds") {
        Some(value) if !value.is_null() => Some(value.clone()),
        _ => fields
            .get("duration")
            .filter(|value| !value.is_null())
            .cloned(),
    }
}

// a body that is not a JSON object gives the exception with the body text, the upstream status and the headers
pub fn decode_transcription_reply(
    body: &[u8],
    status: u16,
    headers: &Headers,
) -> Result<Transcription, OvhCloudError> {
    let mut fields = serde_json::from_slice::<Object>(body).map_err(|_error| OvhCloudError {
        message: decode_replacing_invalid(body),
        status_code: Some(status),
        headers: headers.clone(),
    })?;
    let text = first_text(&fields);
    if let Some(duration) = normalized_duration(&fields) {
        fields.insert(String::from("duration"), duration);
    }
    Ok(Transcription {
        response: TranscriptionResponse {
            text: Some(text),
            extra: Object::new(),
        },
        hidden: fields,
    })
}
