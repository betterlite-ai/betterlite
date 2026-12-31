use betterlite_models::decisions::{HiddenParams, Json};
use indexmap::IndexMap;
use thiserror::Error;

use crate::api::audio_file_input::{
    AudioFile, AudioFileError, AuthorizedAudioFiles, process_audio_file,
};
use crate::api::transcription_contract::{
    AudioTranscriptionFile, AudioTranscriptionFileValue, AudioTranscriptionFiles,
    AudioTranscriptionRequestData, TranscriptionResponse,
};
use crate::edenai_common::{
    JSON_CONTENT_TYPE, MissingApiKey, authorized_headers, endpoint_url, reported_cost,
    set_response_cost,
};
use crate::edenai_image::media::{MediaPlan, PlanInput};
use crate::embedding::reply_error::reply_error;
use crate::transcription::config::{self, TranscriptionFamily};
use crate::transcription::decode::{ReplyFormat, decode_transcription_reply};
use crate::transcription::error::TranscriptionError;

mod tests;

const EXTRA_BODY: &str = "extra_body";

// B515's Whisper list, unchanged; the Whisper default response_format is not applied here
pub const FAMILY: TranscriptionFamily = TranscriptionFamily::Whisper;
pub const SUPPORTED_PARAMS: &[&str] = config::supported_openai_params(FAMILY);

#[derive(Debug, Error)]
pub enum EdenAiTranscriptionError {
    #[error(transparent)]
    Audio(#[from] AudioFileError),
    #[error(transparent)]
    MissingKey(#[from] MissingApiKey),
    #[error("invalid Eden AI audio/transcriptions response: {0}")]
    Decode(#[from] TranscriptionError),
    #[error("{message}")]
    Reply { status: u16, message: String },
}

impl EdenAiTranscriptionError {
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::Audio(_) => 400,
            Self::MissingKey(error) => error.status_code,
            Self::Decode(_) => 502,
            Self::Reply { status, .. } => *status,
        }
    }
}

pub fn plan(input: &PlanInput<'_>) -> Result<MediaPlan, EdenAiTranscriptionError> {
    let headers = authorized_headers(input.headers, input.api_key, input.model, input.env)?;
    let url = endpoint_url(input.api_base, "audio/transcriptions", input.env);
    Ok(MediaPlan { url, headers })
}

pub struct TransformInput<'request> {
    pub model: &'request str,
    pub optional_params: &'request IndexMap<String, Json>,
}

pub fn transform_request(
    input: &TransformInput<'_>,
    audio_file: AudioFile<'_>,
    files: &dyn AuthorizedAudioFiles,
) -> Result<AudioTranscriptionRequestData<IndexMap<String, Json>>, EdenAiTranscriptionError> {
    let audio = process_audio_file(audio_file, files)?;
    let uploaded = AudioTranscriptionFile {
        filename: audio.filename,
        content: audio.file_content,
        content_type: audio.content_type,
    };
    let attachments = AudioTranscriptionFiles::from([(
        "file".to_owned(),
        AudioTranscriptionFileValue::File(uploaded),
    )]);
    Ok(AudioTranscriptionRequestData {
        data: form_fields(input.model, input.optional_params),
        files: Some(attachments),
        content_type: None,
    })
}

// _form_fields: optional params, then the extra_body mapping, then model; a later duplicate keeps its first place
#[must_use]
pub fn form_fields(
    model: &str,
    optional_params: &IndexMap<String, Json>,
) -> IndexMap<String, Json> {
    let mut fields = optional_params.clone();
    if let Some(Json::Object(extras)) = fields.shift_remove(EXTRA_BODY) {
        fields.extend(extras);
        fields.shift_remove(EXTRA_BODY);
    }
    fields.insert("model".to_owned(), Json::Text(model.to_owned()));
    fields
}

#[derive(Debug)]
pub struct TranscriptionReply {
    pub response: TranscriptionResponse,
    pub hidden_params: HiddenParams,
}

pub fn transform_response(
    body: &[u8],
    content_type: Option<&str>,
) -> Result<TranscriptionReply, EdenAiTranscriptionError> {
    let mut hidden_params = HiddenParams::new();
    let (kind, format) = if content_type.is_some_and(|kind| kind.contains(JSON_CONTENT_TYPE)) {
        let payload =
            serde_json::from_slice(body).map_err(|source| TranscriptionError::Json { source })?;
        if let Some(error) = reply_error(&payload) {
            return Err(EdenAiTranscriptionError::Reply {
                status: error.status,
                message: error
                    .message
                    .unwrap_or_else(|| "Error in response object".to_owned()),
            });
        }
        set_response_cost(&mut hidden_params, reported_cost(&payload));
        (Some(JSON_CONTENT_TYPE), ReplyFormat::Transcription)
    } else {
        (None, ReplyFormat::Text)
    };
    let decoded = decode_transcription_reply(body, kind, format)?;
    Ok(TranscriptionReply {
        response: decoded.response,
        hidden_params,
    })
}
