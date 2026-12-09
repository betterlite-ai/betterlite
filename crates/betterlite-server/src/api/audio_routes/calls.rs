use async_trait::async_trait;
use betterlite_core::api::request_form::file_size::UploadErrorFacts;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http::error::HttpError;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::transcription_contract::TranscriptionResponse;
use betterlite_openai::speech::request::SpeechOptions;
use futures_util::stream::BoxStream;
use http::HeaderMap;
use std::collections::BTreeMap;
pub(crate) const CALL_ID_HEADER: &str = "x-litellm-call-id";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioCallType {
    Speech,
    Transcription,
}
pub(crate) struct SpeechCallInput<'call> {
    pub(crate) model: &'call str,
    pub(crate) input: &'call str,
    pub(crate) voice: &'call str,
    pub(crate) options: &'call SpeechOptions,
}
pub(crate) struct ServedSpeech {
    pub(crate) content_type: Option<String>,
    pub(crate) body: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(crate) model_id: String,
    pub(crate) api_base: String,
}
pub(crate) struct TranscriptionCallInput<'call> {
    pub(crate) model: &'call str,
    pub(crate) data: &'call JsonObject,
    pub(crate) upload: &'call ProcessedAudioFile,
}
pub(crate) struct ServedTranscription {
    pub(crate) response: TranscriptionResponse,
    pub(crate) additional_headers: AdditionalHeaders,
    pub(crate) model_id: String,
    pub(crate) api_base: String,
}
#[derive(Debug, Clone)]
pub(crate) enum AudioFailure {
    Proxy(ProxyException),
    Http {
        status: u16,
        detail: String,
        headers: HeaderMap,
    },
    Other(ProxyException),
    Refused {
        facts: UploadErrorFacts,
        message: String,
    },
}
#[async_trait]
pub(crate) trait AudioCalls: Send + Sync {
    async fn speech(&self, call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure>;
    async fn transcription(
        &self,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure>;
}
#[async_trait]
pub(crate) trait AudioHooks: Send + Sync {
    async fn pre_call(
        &self,
        call_type: AudioCallType,
        data: &mut JsonObject,
        call_id: &str,
    ) -> Result<(), AudioFailure>;
    async fn response_headers(
        &self,
        call_type: AudioCallType,
        data: &JsonObject,
    ) -> Result<HeaderMap, AudioFailure>;
}
pub(crate) fn generic_failure(
    message: String,
    error_type: Option<String>,
    param: Option<String>,
    status_code: Option<u16>,
    openai_code: Option<String>,
) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: error_type.unwrap_or_else(|| String::from("None")),
        param: Some(param.unwrap_or_else(|| String::from("None"))),
        code: ExceptionCode::Status(i64::from(status_code.unwrap_or(500))),
        headers: BTreeMap::new(),
        openai_code,
        provider_specific_fields: BTreeMap::new(),
    })
}
pub(crate) fn text_field<'data>(data: &'data JsonObject, name: &str) -> Option<&'data str> {
    match data.get(name) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
pub(crate) fn call_id_headers(call_id: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(String::from(CALL_ID_HEADER), call_id.to_owned())])
}
pub(crate) fn with_call_id(mut exception: ProxyException, call_id: &str) -> ProxyException {
    exception
        .headers
        .entry(String::from(CALL_ID_HEADER))
        .or_insert_with(|| call_id.to_owned());
    exception
}
