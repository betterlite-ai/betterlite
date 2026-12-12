use betterlite_config::sections::studio_identity::DEFAULT_API_BASE as TRANSCRIPTION_DEFAULT_BASE;
use betterlite_config::sections::studio_identity::Settings as TranscriptionSettings;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
use betterlite_openai::api::transcription_contract::AudioTranscriptionData;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::openai_base_config::Object as WireObject;
use betterlite_vertex::studio_transcription::decode::decode_studio_transcription;
use betterlite_vertex::studio_transcription::error::StudioTranscriptionError;
use indexmap::IndexMap;

use super::super::native::transcription::{
    GeminiTranscription, TranscriptionCall, TranscriptionRequest,
};
use super::{StudioFailure, StudioTranscriptionInput, StudioTranscriptionReply, bounded, to_wire};

pub(super) fn transcription_call(
    settings: &VertexDispatchSettings,
    input: &StudioTranscriptionInput<'_>,
) -> Result<TranscriptionCall, StudioFailure> {
    let adapter = GeminiTranscription {
        settings: transcription_settings(settings),
    };
    // the supported params are picked out of the form fields, so the model field beside them never reaches the body
    let params: WireObject = to_wire(input.data)?;
    let optional = WireObject::new();
    adapter
        .prepare(&TranscriptionRequest {
            model: input.model,
            audio: input.audio,
            non_default_params: &params,
            optional_params: &optional,
            caller_headers: &IndexMap::new(),
            api_key: input.api_key,
            api_base: input.api_base,
        })
        .map_err(|error| transcription_failure(&error))
}

// GeminiModelInfo.get_api_key reads the explicit key, then GOOGLE_API_KEY, then GEMINI_API_KEY.
fn transcription_settings(settings: &VertexDispatchSettings) -> TranscriptionSettings {
    TranscriptionSettings {
        environment_key: settings.environment_key.clone(),
        generic_api_key: settings.generic_api_key.clone(),
        api_base: settings
            .gemini_api_base
            .clone()
            .unwrap_or_else(|| String::from(TRANSCRIPTION_DEFAULT_BASE)),
    }
}

pub(super) fn audio_body(call: &TranscriptionCall) -> Result<Vec<u8>, StudioFailure> {
    match &call.data.data {
        AudioTranscriptionData::Object(object) => {
            serde_json::to_vec(object).map_err(|source| StudioFailure::internal(source.to_string()))
        }
        AudioTranscriptionData::Bytes(bytes) => Ok(bytes.clone()),
    }
}

// LiteLLM raises GeminiError for every transcription failure, and it carries the status.
fn transcription_failure(error: &StudioTranscriptionError) -> StudioFailure {
    StudioFailure {
        status: error.status_code().map_or(500, bounded),
        message: error.to_string(),
    }
}

pub(super) fn transcription_reply(
    response: &UpstreamResponse,
) -> Result<StudioTranscriptionReply, StudioFailure> {
    if !(200..300).contains(&response.status) {
        return Err(StudioFailure::upstream(response.status, &response.body));
    }
    let decoded =
        decode_studio_transcription(response).map_err(|error| transcription_failure(&error))?;
    let projected = set_provider_response_headers(
        &AdditionalHeaders::default(),
        &flatten_headers(&response.headers),
    );
    Ok(StudioTranscriptionReply {
        response: decoded,
        additional_headers: projected.additional_headers,
    })
}
