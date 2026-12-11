use std::io;

use betterlite_config::sections::studio_identity::Settings;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionRequestData, TranscriptionResponse,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::studio_interactions::credentials::{RequestHeaders, StudioParams};
use betterlite_vertex::studio_interactions::error::StudioInteractionError;
use betterlite_vertex::studio_interactions::urls::create_url;
use betterlite_vertex::studio_transcription::decode::decode_studio_transcription;
use betterlite_vertex::studio_transcription::error::StudioTranscriptionError;
use betterlite_vertex::studio_transcription::request::{
    map_openai_params, transform_audio_request, validate_environment,
};
use betterlite_vertex::studio_transcription::{SUPPORTED_PARAMS, SUPPORTS_SUBTITLE_SYNTHESIS};
use indexmap::IndexMap;
use secrecy::SecretString;

// B1366's transcription over B1122's execution steps: LiteLLM's parameter map, environment, URL and
// interaction body, with the reply decoded back into an OpenAI transcription.
#[derive(Clone, Debug, Default)]
pub struct GeminiTranscription {
    pub settings: Settings,
}

#[derive(Clone, Debug)]
pub struct TranscriptionRequest<'request> {
    pub model: &'request str,
    pub audio: &'request ProcessedAudioFile,
    pub non_default_params: &'request Object,
    pub optional_params: &'request Object,
    pub caller_headers: &'request IndexMap<String, String>,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
}

#[derive(Clone, Debug)]
pub struct TranscriptionCall {
    pub url: String,
    pub headers: RequestHeaders,
    pub data: AudioTranscriptionRequestData,
}

impl GeminiTranscription {
    #[must_use]
    pub fn supported_openai_params(&self) -> Vec<String> {
        SUPPORTED_PARAMS
            .iter()
            .map(|name| String::from(*name))
            .collect()
    }

    // the toggle is a constant, so a mutant of its value is equivalent and cannot be caught
    #[cfg_attr(test, mutants::skip)]
    #[must_use]
    pub const fn supports_subtitle_synthesis(&self) -> bool {
        SUPPORTS_SUBTITLE_SYNTHESIS
    }

    // LiteLLM's order: map the params, validate the environment, build the URL, then the body.
    pub fn prepare(
        &self,
        request: &TranscriptionRequest<'_>,
    ) -> Result<TranscriptionCall, StudioTranscriptionError> {
        let params = StudioParams {
            api_key: request.api_key.cloned(),
        };
        let mapped = map_openai_params(request.non_default_params, request.optional_params);
        let headers = validate_environment(request.caller_headers, &params, &self.settings)?;
        // the key check validate_environment just passed is create_url's only failure
        let url =
            create_url(request.api_base, &params, false, &self.settings).map_err(|error| {
                match error {
                    StudioInteractionError::MissingApiKey => {
                        StudioTranscriptionError::MissingApiKey
                    }
                    other @ (StudioInteractionError::MissingTarget
                    | StudioInteractionError::ImageConfigNotObject
                    | StudioInteractionError::InteractionId(_)
                    | StudioInteractionError::ResponseTooLarge { .. }
                    | StudioInteractionError::Gemini { .. }
                    | StudioInteractionError::Record(_)) => StudioTranscriptionError::Json {
                        source: serde_json::Error::io(io::Error::other(other.to_string())),
                    },
                }
            })?;
        let data = transform_audio_request(request.model, request.audio, &mapped)?;
        Ok(TranscriptionCall { url, headers, data })
    }

    pub fn decode(
        &self,
        reply: &UpstreamResponse,
    ) -> Result<TranscriptionResponse, StudioTranscriptionError> {
        decode_studio_transcription(reply)
    }
}
