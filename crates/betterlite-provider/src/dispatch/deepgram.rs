use betterlite_core::api::deepgram::transcription::request::{
    self as deepgram, DeepgramTranscriptionConfig,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionData, AudioTranscriptionRequestData, TranscriptionResponse,
};
use betterlite_openai::openai_base_config::Object;
use secrecy::SecretString;
use serde_json::Value;

use super::RESPONSE_FAILURE;
use crate::api::transcription_contract::{
    AudioFile, AudioTranscriptionConfig, TranscriptionContractError,
};
use crate::api::transcription_http::config::{
    ConfigFailure, Headers, TranscriptionHttpConfig, UrlInput, Validation,
};

// The Deepgram config: a Token header and the raw audio bytes posted to /listen with a model query.
pub struct DeepgramTranscription {
    pub settings: DeepgramTranscriptionConfig,
}

impl AudioTranscriptionConfig for DeepgramTranscription {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        deepgram::SUPPORTED_OPENAI_PARAMS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    fn transform_audio_request(
        &self,
        _model: &str,
        audio_file: &AudioFile<'_>,
        _optional_params: &Object,
        _litellm_params: &Object,
    ) -> Result<AudioTranscriptionRequestData, TranscriptionContractError> {
        Ok(AudioTranscriptionRequestData {
            data: AudioTranscriptionData::Bytes(audio_file.content.to_vec()),
            files: None,
            content_type: None,
        })
    }

    fn transform_audio_response(
        &self,
        raw_response: &UpstreamResponse,
    ) -> Result<TranscriptionResponse, TranscriptionContractError> {
        let Ok(transcript) = deepgram::decode_deepgram_transcript(&raw_response.body) else {
            return Err(RESPONSE_FAILURE);
        };
        let text = transcript.text.clone();
        let Ok(Value::Object(mut extra)) = serde_json::to_value(&transcript) else {
            return Err(RESPONSE_FAILURE);
        };
        // LiteLLM keeps the complete answer in hidden params, never in the response body
        extra.remove("text");
        extra.remove("hidden_params");
        Ok(TranscriptionResponse { text, extra })
    }
}

impl TranscriptionHttpConfig for DeepgramTranscription {
    fn validate_environment(&self, input: &Validation<'_>) -> Result<Headers, ConfigFailure> {
        let explicit = input
            .api_key
            .filter(|key| !key.is_empty())
            .map(SecretString::from);
        Ok(self.settings.validate_environment(explicit.as_ref()))
    }

    fn complete_transcription_url(&self, input: &UrlInput<'_>) -> Result<String, ConfigFailure> {
        Ok(self
            .settings
            .complete_url(input.api_base, input.model, input.optional_params))
    }
}
