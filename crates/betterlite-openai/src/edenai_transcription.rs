use std::str::from_utf8;

use betterlite_models::decisions::{HiddenParams, Json};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Value;
use thiserror::Error;

use crate::api::audio_file_input::{
    AudioFile, AudioFileError, AuthorizedAudioFiles, process_audio_file,
};
use crate::api::transcription_contract::{
    AudioTranscriptionData, AudioTranscriptionFile, AudioTranscriptionFileValue,
    AudioTranscriptionFiles, AudioTranscriptionRequestData, TranscriptionResponse,
};
use crate::edenai_common::{
    EdenAiEnv, JSON_CONTENT_TYPE, MissingApiKey, authorized_headers, endpoint_url,
    reported_cost_from_bytes, set_response_cost,
};
use crate::openai_base_config::{Headers, Object};
use crate::transcription::config::{self, TranscriptionFamily};
use crate::transcription::decode::{ReplyFormat, decode_transcription_reply};
use crate::transcription::error::TranscriptionError;

mod tests;

pub use crate::edenai_common::get_error_class;

const EXTRA_BODY: &str = "extra_body";
const FILE_FIELD: &str = "file";
const MODEL: &str = "model";
const TRANSCRIPTIONS_PATH: &str = "audio/transcriptions";

// B515's Whisper list, unchanged; the Whisper default response_format is not applied here
pub const SUPPORTED_PARAMS: &[&str] = config::supported_openai_params(TranscriptionFamily::Whisper);

#[derive(Debug, Error)]
pub enum EdenAiTranscriptionError {
    #[error(transparent)]
    Audio(#[from] AudioFileError),
    #[error(transparent)]
    MissingKey(#[from] MissingApiKey),
    #[error("the Eden AI audio/transcriptions reply {problem}")]
    Reply { problem: &'static str },
    #[error(transparent)]
    Decode(#[from] TranscriptionError),
}

impl EdenAiTranscriptionError {
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::Audio(_) => 400,
            Self::MissingKey(error) => error.status_code,
            Self::Reply { .. } | Self::Decode(_) => 502,
        }
    }
}

// B515's Whisper mapping, unchanged
#[must_use]
pub fn map_openai_params(non_default_params: &IndexMap<String, Json>) -> IndexMap<String, Json> {
    config::map_openai_params(TranscriptionFamily::Whisper, non_default_params)
}

pub struct PlanInput<'request> {
    pub model: &'request str,
    pub headers: &'request Headers,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub env: &'request EdenAiEnv,
}

pub struct TranscriptionPlan {
    pub url: String,
    pub headers: Headers,
}

// the authorized headers with no Content-Type, since the body is multipart, and Eden's transcriptions path
pub fn plan(input: &PlanInput<'_>) -> Result<TranscriptionPlan, EdenAiTranscriptionError> {
    let headers = authorized_headers(input.headers, input.api_key, input.model, input.env)?;
    let url = endpoint_url(input.api_base, TRANSCRIPTIONS_PATH, input.env);
    Ok(TranscriptionPlan { url, headers })
}

pub struct TransformInput<'request> {
    pub model: &'request str,
    pub optional_params: &'request IndexMap<String, Json>,
}

// transform_audio_transcription_request: the processed file is one named "file" part, and the form keeps its order
pub fn transform_request(
    input: &TransformInput<'_>,
    audio_file: AudioFile<'_>,
    files: &dyn AuthorizedAudioFiles,
) -> Result<AudioTranscriptionRequestData, EdenAiTranscriptionError> {
    let audio = process_audio_file(audio_file, files)?;
    let uploaded = AudioTranscriptionFile {
        filename: audio.filename,
        content: audio.file_content,
        content_type: audio.content_type,
    };
    let mut attachments = AudioTranscriptionFiles::new();
    attachments.insert(
        FILE_FIELD.to_owned(),
        AudioTranscriptionFileValue::File(uploaded),
    );
    Ok(AudioTranscriptionRequestData {
        data: AudioTranscriptionData::Pairs(form_fields(input.model, input.optional_params)),
        files: Some(attachments),
        content_type: None,
    })
}

// _form_fields: optional params, then the extra_body mapping, then model; a later duplicate keeps its first place
#[must_use]
pub fn form_fields(model: &str, optional_params: &IndexMap<String, Json>) -> Vec<(String, Json)> {
    let mut fields = Vec::new();
    for (name, value) in optional_params {
        set_field(&mut fields, name, value.clone());
    }
    if let Some(Json::Object(extras)) = optional_params.get(EXTRA_BODY) {
        for (name, value) in extras {
            set_field(&mut fields, name, value.clone());
        }
    }
    set_field(&mut fields, MODEL, Json::Text(model.to_owned()));
    fields
}

fn set_field(fields: &mut Vec<(String, Json)>, name: &str, value: Json) {
    if name == EXTRA_BODY {
        return;
    }
    if let Some(existing) = fields
        .iter_mut()
        .find(|(existing, _value)| existing == name)
    {
        existing.1 = value;
        return;
    }
    fields.push((name.to_owned(), value));
}

pub struct TranscriptionReply {
    pub response: TranscriptionResponse,
    pub hidden_params: HiddenParams,
}

// transform_audio_transcription_response: a plain-text body is the text, a JSON one goes through B004 and carries Eden's cost
pub fn transform_response(
    body: &[u8],
    content_type: Option<&str>,
) -> Result<TranscriptionReply, EdenAiTranscriptionError> {
    if !content_type.is_some_and(|kind| kind.contains(JSON_CONTENT_TYPE)) {
        let text = from_utf8(body).map_err(|source| {
            EdenAiTranscriptionError::Decode(TranscriptionError::Utf8 { source })
        })?;
        return Ok(TranscriptionReply {
            response: TranscriptionResponse {
                text: Some(text.to_owned()),
                extra: Object::new(),
            },
            hidden_params: HiddenParams::new(),
        });
    }
    let payload: Value =
        serde_json::from_slice(body).map_err(|_invalid| EdenAiTranscriptionError::Reply {
            problem: "is not valid JSON",
        })?;
    if !payload.is_object() {
        return Err(EdenAiTranscriptionError::Reply {
            problem: "is not a JSON object",
        });
    }
    let decoded =
        decode_transcription_reply(body, Some(JSON_CONTENT_TYPE), ReplyFormat::Transcription)?;
    let mut hidden_params = HiddenParams::new();
    set_response_cost(&mut hidden_params, reported_cost_from_bytes(body));
    Ok(TranscriptionReply {
        response: decoded.response,
        hidden_params,
    })
}
