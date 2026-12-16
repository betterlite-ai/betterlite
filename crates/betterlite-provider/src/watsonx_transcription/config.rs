use std::sync::{Mutex, PoisonError};

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionData, AudioTranscriptionRequestData, TranscriptionResponse,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::watsonx_audio::WatsonxAudioConfig;
use betterlite_openai::watsonx_audio::error::WatsonxAudioError;
// ast-grep-ignore: no-long-names
use betterlite_openai::watsonx_audio::reply::decode_watsonx_transcription_reply;
use betterlite_openai::watsonx_audio::request::{
    SUPPORTED_OPENAI_PARAMS, WatsonxTranscriptionRequest,
};
use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::transport::WatsonxTransport;
use http::header::HeaderMap;
use serde_json::Value;
use uuid::Uuid;

use super::error::WatsonxTranscriptionError;
use crate::api::transcription_contract::{
    AudioFile, AudioTranscriptionConfig, TranscriptionContractError,
};
use crate::api::transcription_http::config::{
    ConfigFailure, Headers, TranscriptionHttpConfig, UrlInput, Validation,
};

// B5842 supplies the body and the reply; this adapter hands each of its failures back to the operation
pub(super) struct BoundConfig<'auth, T> {
    auth: &'auth WatsonxAuth<T>,
    headers: Headers,
    failure: Mutex<Option<WatsonxAudioError>>,
}

impl<'auth, T> BoundConfig<'auth, T> {
    pub(super) const fn new(auth: &'auth WatsonxAuth<T>, headers: Headers) -> Self {
        Self {
            auth,
            headers,
            failure: Mutex::new(None),
        }
    }

    #[must_use]
    pub(super) fn take_failure(&self) -> Option<WatsonxAudioError> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

// auth resolves asynchronously before the executor runs, so its result arrives already validated
pub(super) fn header_index(headers: &HeaderMap) -> Result<Headers, WatsonxTranscriptionError> {
    let mut resolved = Headers::new();
    for (name, value) in headers {
        let text = value
            .to_str()
            .map_err(|source| WatsonxTranscriptionError::Header {
                name: name.as_str().to_owned(),
                source,
            })?;
        resolved.insert(name.as_str().to_owned(), text.to_owned());
    }
    Ok(resolved)
}

impl<T: WatsonxTransport> AudioTranscriptionConfig for BoundConfig<'_, T> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_OPENAI_PARAMS.map(str::to_owned).to_vec()
    }

    fn transform_audio_request(
        &self,
        model: &str,
        audio_file: &AudioFile<'_>,
        optional_params: &Object,
        _litellm_params: &Object,
    ) -> Result<AudioTranscriptionRequestData, TranscriptionContractError> {
        let processed = ProcessedAudioFile {
            file_content: audio_file.content.to_vec(),
            filename: audio_file.filename.to_owned(),
            content_type: audio_file.content_type.to_owned(),
        };
        let transformed = WatsonxAudioConfig { auth: self.auth }.transform_audio_request(
            model,
            processed,
            optional_params,
        );
        match transformed {
            Ok(request) => request_data(request),
            Err(error) => {
                *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                Err(TranscriptionContractError::MissingRequestTransform)
            }
        }
    }

    fn transform_audio_response(
        &self,
        raw_response: &UpstreamResponse,
    ) -> Result<TranscriptionResponse, TranscriptionContractError> {
        // ast-grep-ignore: no-long-names
        match decode_watsonx_transcription_reply(&raw_response.body) {
            Ok(response) => Ok(response),
            Err(error) => {
                *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                Err(TranscriptionContractError::UnexpectedResponseTransform)
            }
        }
    }
}

impl<T: WatsonxTransport> TranscriptionHttpConfig for BoundConfig<'_, T> {
    fn validate_environment(&self, _input: &Validation<'_>) -> Result<Headers, ConfigFailure> {
        Ok(self.headers.clone())
    }

    fn complete_transcription_url(&self, input: &UrlInput<'_>) -> Result<String, ConfigFailure> {
        let complete = WatsonxAudioConfig { auth: self.auth }
            .get_complete_url(input.api_base, input.optional_params);
        match complete {
            Ok(url) => Ok(url),
            Err(error) => {
                *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                Err(ConfigFailure {
                    message: String::from("the watsonx audio endpoint URL could not be built"),
                })
            }
        }
    }
}

// Keep LiteLLM's field order, which the shared map-based multipart contract cannot represent
fn request_data(
    request: WatsonxTranscriptionRequest,
) -> Result<AudioTranscriptionRequestData, TranscriptionContractError> {
    let mut parts = Vec::new();
    for (name, value) in request.fields {
        match value {
            Value::Null => {}
            Value::Array(values) => {
                for value in values {
                    parts.push(text_part(&name, value)?);
                }
            }
            value => parts.push(text_part(&name, value)?),
        }
    }
    parts.push(MultipartPart {
        name: String::from("file"),
        file_name: Some(request.file.filename),
        content_type: Some(request.file.content_type),
        data: request.file.file_content,
    });
    let (boundary, body) = loop {
        let candidate = format!("betterlite-{}", Uuid::new_v4().simple());
        match encode(&candidate, &parts) {
            Ok(body) => break (candidate, body),
            Err(TransportError::MultipartBoundary { .. }) => continue,
            Err(_) => return Err(TranscriptionContractError::MissingRequestTransform),
        }
    };
    let content_type = format!("multipart/form-data; boundary={boundary}");
    Ok(AudioTranscriptionRequestData {
        data: AudioTranscriptionData::Bytes(body),
        files: None,
        content_type: Some(content_type),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::request_data;
    use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
    use betterlite_openai::watsonx_audio::request::WatsonxTranscriptionRequest;

    #[test]
    fn request_data_preserves_provider_multipart_order_and_file_metadata() {
        let request = WatsonxTranscriptionRequest {
            fields: vec![
                (String::from("model"), json!("granite")),
                (String::from("project_id"), json!("project")),
                (String::from("language"), json!("en")),
            ],
            file: ProcessedAudioFile {
                file_content: b"audio".to_vec(),
                filename: String::from("audio.wav"),
                content_type: String::from("audio/wav"),
            },
        };
        let data = request_data(request).expect("the request fields are scalar values");
        let crate::api::transcription_contract::AudioTranscriptionData::Bytes(body) = data.data
        else {
            panic!("Watsonx sends the ordered multipart body as raw bytes");
        };
        let body = String::from_utf8(body).expect("multipart is text around the audio bytes");
        let model = body.find("name=\"model\"").expect("model field");
        let project = body.find("name=\"project_id\"").expect("project field");
        let language = body.find("name=\"language\"").expect("language field");
        let file = body
            .find("name=\"file\"; filename=\"audio.wav\"")
            .expect("file field");
        assert!(model < project && project < language && language < file);
        assert!(body.contains("Content-Type: audio/wav"));
        assert!(body.contains("\r\n\r\naudio\r\n"));
        assert!(data.files.is_none());
        assert!(
            data.content_type
                .as_deref()
                .is_some_and(|value| value.starts_with("multipart/form-data; boundary="))
        );
    }
}

fn text_part(name: &str, value: Value) -> Result<MultipartPart, TranscriptionContractError> {
    let text = match value {
        Value::String(text) => text,
        Value::Number(number) => number.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Null => String::new(),
        Value::Array(_) | Value::Object(_) => {
            return Err(TranscriptionContractError::MissingRequestTransform);
        }
    };
    Ok(MultipartPart {
        name: name.to_owned(),
        file_name: None,
        content_type: None,
        data: text.into_bytes(),
    })
}
