use betterlite_core::api::elevenlabs::transcription::{auth, endpoint, mapping, request, response};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionData, AudioTranscriptionRequestData, TranscriptionResponse,
};
use betterlite_openai::openai_base_config::Object;
use secrecy::SecretString;
use serde_json::Value;
use uuid::Uuid;

use super::{CONTRACT_FAILURE, RESPONSE_FAILURE};
use crate::api::transcription_contract::{
    AudioFile, AudioTranscriptionConfig, TranscriptionContractError,
};
use crate::api::transcription_http::config::{
    ConfigFailure, Headers, TranscriptionHttpConfig, UrlInput, Validation,
};

// The ElevenLabs transcription config: xi-api-key auth and one multipart post to /v1/speech-to-text.
pub struct ElevenLabsTranscription {
    pub api_key: Option<SecretString>,
    pub api_base: String,
}

impl AudioTranscriptionConfig for ElevenLabsTranscription {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        mapping::SUPPORTED_OPENAI_PARAMS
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
        let Ok(form) = request::transform_request(
            model,
            &ProcessedAudioFile {
                file_content: audio_file.content.to_vec(),
                filename: audio_file.filename.to_owned(),
                content_type: audio_file.content_type.to_owned(),
            },
            optional_params,
        ) else {
            return Err(CONTRACT_FAILURE);
        };
        // the fields keep LiteLLM's order and the file its own name and media type
        let mut parts = Vec::with_capacity(form.fields.len() + 1);
        for (name, text) in &form.fields {
            parts.push(MultipartPart {
                name: name.clone(),
                file_name: None,
                content_type: None,
                data: text.as_bytes().to_vec(),
            });
        }
        parts.push(form.file);
        let boundary = Uuid::new_v4().simple().to_string();
        let Ok(body) = encode(&boundary, &parts) else {
            return Err(CONTRACT_FAILURE);
        };
        Ok(AudioTranscriptionRequestData {
            data: AudioTranscriptionData::Bytes(body),
            files: None,
            content_type: Some(format!("multipart/form-data; boundary={boundary}")),
        })
    }

    fn transform_audio_response(
        &self,
        raw_response: &UpstreamResponse,
    ) -> Result<TranscriptionResponse, TranscriptionContractError> {
        let Ok(transcript) =
            response::decode_eleven_transcript(&raw_response.body, response::MAX_REPLY_BYTES)
        else {
            return Err(RESPONSE_FAILURE);
        };
        let text = transcript.text.clone();
        let Ok(Value::Object(mut extra)) = serde_json::to_value(&transcript) else {
            return Err(RESPONSE_FAILURE);
        };
        extra.remove("text");
        Ok(TranscriptionResponse { text, extra })
    }
}

impl TranscriptionHttpConfig for ElevenLabsTranscription {
    fn validate_environment(&self, input: &Validation<'_>) -> Result<Headers, ConfigFailure> {
        let explicit = input
            .api_key
            .filter(|key| !key.is_empty())
            .map(SecretString::from);
        let keys = auth::TranscriptionKeys {
            explicit: explicit.as_ref(),
            environment: self.api_key.as_ref(),
        };
        auth::validate_environment(input.headers, &keys).map_err(|error| ConfigFailure {
            message: error.to_string(),
        })
    }

    fn complete_transcription_url(&self, input: &UrlInput<'_>) -> Result<String, ConfigFailure> {
        Ok(endpoint::complete_url(input.api_base, &self.api_base))
    }
}
