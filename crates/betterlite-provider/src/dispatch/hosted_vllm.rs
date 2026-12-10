use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionData, AudioTranscriptionFileValue, AudioTranscriptionFiles,
    AudioTranscriptionRequestData, TranscriptionResponse,
};
use betterlite_openai::hosted_vllm_media::transcription as hosted_vllm;
use betterlite_openai::openai_base_config::Object;
use indexmap::IndexMap;
use serde_json::Value;

use super::{CONTRACT_FAILURE, RESPONSE_FAILURE};
use crate::api::transcription_contract::{
    AudioFile, AudioTranscriptionConfig, TranscriptionContractError,
};
use crate::api::transcription_http::config::{
    ConfigFailure, Headers, TranscriptionHttpConfig, UrlInput, Validation,
};

// OpenAIWhisperAudioTranscriptionConfig's five names, inherited by the hosted_vllm config
const WHISPER_SUPPORTED: [&str; 5] = [
    "language",
    "prompt",
    "response_format",
    "temperature",
    "timestamp_granularities",
];

// TranscriptionResponse.model_fields: a whisper reply must carry at least one of these
const RESPONSE_FIELDS: [&str; 6] = ["text", "language", "task", "duration", "words", "segments"];

// The hosted_vllm config: OpenAI Whisper's headers and body, with B8151 building the URL and the fields.
pub struct HostedVllmTranscription {
    pub api_key: String,
}

impl AudioTranscriptionConfig for HostedVllmTranscription {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        WHISPER_SUPPORTED
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    fn transform_audio_request(
        &self,
        model: &str,
        audio_file: &AudioFile<'_>,
        optional_params: &Object,
        _litellm_params: &Object,
    ) -> Result<AudioTranscriptionRequestData, TranscriptionContractError> {
        let Ok(options) = serde_json::from_value::<IndexMap<String, Json>>(Value::Object(
            optional_params.clone(),
        )) else {
            return Err(CONTRACT_FAILURE);
        };
        // ast-grep-ignore: no-long-names - B8151 names the transform it exports
        let Ok(data) = hosted_vllm::transform_audio_transcription_request(model, &options) else {
            return Err(CONTRACT_FAILURE);
        };
        let mut fields = Object::new();
        if let Some(selected) = data.model {
            let Ok(value) = serde_json::to_value(selected) else {
                return Err(CONTRACT_FAILURE);
            };
            fields.insert(String::from("model"), value);
        }
        for (name, value) in data.options {
            let Ok(encoded) = serde_json::to_value(value) else {
                return Err(CONTRACT_FAILURE);
            };
            fields.insert(name, encoded);
        }
        let mut files = AudioTranscriptionFiles::new();
        files.insert(
            String::from("file"),
            AudioTranscriptionFileValue::Bytes(audio_file.content.to_vec()),
        );
        Ok(AudioTranscriptionRequestData {
            data: AudioTranscriptionData::Object(fields),
            files: Some(files),
            content_type: None,
        })
    }

    fn transform_audio_response(
        &self,
        raw_response: &UpstreamResponse,
    ) -> Result<TranscriptionResponse, TranscriptionContractError> {
        let fields = match serde_json::from_slice::<Value>(&raw_response.body) {
            Ok(Value::Object(fields)) => fields,
            Ok(
                Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::String(_)
                | Value::Array(_),
            ) => return Err(RESPONSE_FAILURE),
            // Whisper keeps a non-JSON reply only when the response was not declared JSON
            Err(_error) => {
                if is_json_reply(raw_response) {
                    return Err(RESPONSE_FAILURE);
                }
                return Ok(TranscriptionResponse {
                    text: Some(String::from_utf8_lossy(&raw_response.body).into_owned()),
                    extra: Object::new(),
                });
            }
        };
        if !RESPONSE_FIELDS
            .iter()
            .any(|name| fields.contains_key(*name))
        {
            return Err(RESPONSE_FAILURE);
        }
        let Ok(response) = serde_json::from_value(Value::Object(fields)) else {
            return Err(RESPONSE_FAILURE);
        };
        Ok(response)
    }
}

impl TranscriptionHttpConfig for HostedVllmTranscription {
    fn validate_environment(&self, input: &Validation<'_>) -> Result<Headers, ConfigFailure> {
        let key = input
            .api_key
            .filter(|key| !key.is_empty())
            .unwrap_or(&self.api_key);
        let mut headers = input.headers.clone();
        headers.insert(String::from("Authorization"), format!("Bearer {key}"));
        Ok(headers)
    }

    fn complete_transcription_url(&self, input: &UrlInput<'_>) -> Result<String, ConfigFailure> {
        hosted_vllm::get_complete_url(input.api_base).map_err(|error| ConfigFailure {
            message: error.to_string(),
        })
    }
}

fn is_json_reply(response: &UpstreamResponse) -> bool {
    response
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"))
}
