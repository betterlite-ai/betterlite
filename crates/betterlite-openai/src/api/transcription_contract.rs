use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use serde::{Deserialize, Serialize};

use crate::openai_base_config::Object;

// LiteLLM's request data is a form or JSON object, an ordered list of form pairs, or the raw audio bytes
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AudioTranscriptionData {
    Object(Object),
    Pairs(Vec<(String, Json)>),
    Bytes(Vec<u8>),
}

// httpx's (filename, content, content_type) file tuple: the name and type are sent exactly as given
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTranscriptionFile {
    pub filename: String,
    pub content: Vec<u8>,
    pub content_type: String,
}

// A multipart file value is text, raw bytes or a named file, as LiteLLM's files dict allows
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AudioTranscriptionFileValue {
    Text(String),
    Bytes(Vec<u8>),
    File(AudioTranscriptionFile),
}

pub type AudioTranscriptionFiles = BTreeMap<String, AudioTranscriptionFileValue>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTranscriptionRequestData {
    pub data: AudioTranscriptionData,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<AudioTranscriptionFiles>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

// TranscriptionResponse is an OpenAIObject, so text is its one declared field and providers add the rest
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptionResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(flatten)]
    pub extra: Object,
}
