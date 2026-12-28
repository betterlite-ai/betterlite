use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::speech_call::DeploymentOptions;
use betterlite_core::api::speech_call::call::SpeechCall;
use betterlite_core::api::speech_providers::operations::check_extra_headers;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http::error::HttpError;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::api::transcription_contract::TranscriptionResponse;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::request::SpeechOptions;
use betterlite_router::routing_timeouts::plan::RequestTimeouts;
use futures_util::stream::BoxStream;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::SecretString;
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
    pub(crate) voice: Option<SpeechVoice>,
    pub(crate) headers_supplied: bool,
    pub(crate) response_format: Option<String>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) options: SpeechOptions,
    pub(crate) timeouts: RequestTimeouts,
}
impl SpeechCallInput<'_> {
    pub(super) fn provider_request(
        mut self,
        deployment: &ChatDeployment,
        timeout_seconds: f64,
    ) -> Result<(SpeechCall, Vec<String>), AudioFailure> {
        let model = &deployment.litellm_model;
        let versions = if model.starts_with("runwayml/") {
            combine_runway_versions(&mut self.options.extra_headers)
        } else {
            if !model.starts_with("minimax/") {
                self.named_voice()?;
            }
            Vec::new()
        };
        let options = self.options;
        let mut kwargs = Object::new();
        if self.headers_supplied {
            let headers = serde_json::to_value(&options.extra_headers).map_err(|source| {
                AudioFailure::Other(generic_failure(source.to_string(), None, None, None, None))
            })?;
            kwargs.insert(String::from("extra_headers"), headers);
        }
        let request = SpeechCall {
            model: model.clone(),
            input: self.input.to_owned(),
            voice: self.voice,
            api_key: self.api_key.or_else(|| deployment.api_key.clone()),
            api_base: Some(deployment.api_base.clone()).filter(|base| !base.is_empty()),
            api_version: None,
            organization: deployment.organization.clone(),
            project: None,
            custom_llm_provider: None,
            base_url: None,
            max_retries: None,
            timeout_seconds: Some(timeout_seconds),
            metadata: None,
            response_format: self.response_format,
            speed: options.speed,
            instructions: options.instructions,
            headers: None,
            client: None,
            shared_session: None,
            aspeech: true,
            kwargs,
        };
        Ok((request, versions))
    }

    pub(super) fn inherit(&mut self, defaults: &DeploymentOptions) -> Result<(), AudioFailure> {
        self.options.speed = self.options.speed.or(defaults.speed);
        if self.response_format.is_none()
            && let Some(Json::Text(format)) = &defaults.response_format
        {
            self.response_format = Some(format.clone());
        }
        if self.voice.is_none() {
            self.voice = serde_json::to_value(&defaults.voice)
                .and_then(serde_json::from_value)
                .map_err(|source| {
                    AudioFailure::Other(generic_failure(source.to_string(), None, None, None, None))
                })?;
        }
        if !self.headers_supplied
            && let Some(headers) = &defaults.extra_headers
        {
            validate_speech_headers(headers)?;
            self.options.extra_headers.clone_from(headers);
            self.headers_supplied = true;
        }
        Ok(())
    }

    pub(super) fn named_voice(&self) -> Result<&str, AudioFailure> {
        match &self.voice {
            Some(SpeechVoice::Name(name)) => Ok(name),
            None | Some(SpeechVoice::Options(_)) => Err(AudioFailure::Other(generic_failure(
                String::from("the speech request has no voice"),
                None,
                None,
                None,
                None,
            ))),
        }
    }
}

fn combine_runway_versions(headers: &mut IndexMap<String, String>) -> Vec<String> {
    const CANONICAL: &str = "X-Runway-Version";
    let name = if headers.contains_key(CANONICAL) {
        CANONICAL
    } else {
        "x-runway-version"
    };
    // Fold aliases before the JSON map sorts the keys, retaining the canonical key's override.
    let values: Vec<String> = headers
        .extract_if(.., |key, _value| key.eq_ignore_ascii_case(CANONICAL))
        .map(|(_key, value)| value)
        .collect();
    if !values.is_empty() {
        headers.insert(name.to_owned(), values.join(", "));
    }
    values
}

pub(super) fn validate_speech_headers(
    headers: &IndexMap<String, String>,
) -> Result<(), AudioFailure> {
    check_extra_headers(headers).map_err(|error| {
        AudioFailure::Other(generic_failure(
            error.to_string(),
            Some(String::from("invalid_request_error")),
            Some(String::from("extra_headers")),
            Some(400),
            None,
        ))
    })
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
    // the key a cache hit carries for x-litellm-cache-key; a provider answer has none
    pub(crate) cache_key: Option<String>,
}
#[derive(Debug, Clone)]
pub(crate) enum AudioFailure {
    Proxy(Box<ProxyException>),
    Http(Box<HttpFailure>),
    Other(Box<ProxyException>),
}

#[derive(Debug, Clone)]
pub(crate) struct HttpFailure {
    pub(crate) status: u16,
    pub(crate) detail: String,
    pub(crate) headers: HeaderMap,
}
#[async_trait]
pub(crate) trait AudioCalls: Send + Sync {
    async fn speech(&self, call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure>;
    async fn transcription(
        &self,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure>;
}
// the ProxyLogging steps LiteLLM's speech and transcription handlers call around the provider call
#[async_trait]
pub(crate) trait AudioHooks: Send + Sync {
    async fn pre_call_hook(
        &self,
        call_type: AudioCallType,
        key: &UserAPIKeyAuth,
        data: &mut JsonObject,
    ) -> Result<(), AudioFailure>;
    fn request_succeeded(&self, call_id: &str);
    async fn response_headers_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: &JsonObject,
        response: &JsonValue,
        request_headers: &HeaderMap,
    ) -> HeaderMap;
    async fn post_call_failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: &JsonObject,
        failure: &AudioFailure,
    );
}
pub(crate) fn generic_failure(
    message: String,
    error_type: Option<String>,
    param: Option<String>,
    status_code: Option<u16>,
    openai_code: Option<String>,
) -> Box<ProxyException> {
    Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: error_type.unwrap_or_else(|| String::from("None")),
        param: Some(param.unwrap_or_else(|| String::from("None"))),
        code: ExceptionCode::Status(i64::from(status_code.unwrap_or(500))),
        headers: BTreeMap::new(),
        openai_code,
        provider_specific_fields: BTreeMap::new(),
    }))
}
pub(crate) fn text_field<'data>(data: &'data JsonObject, name: &str) -> Option<&'data str> {
    match data.get(name) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
pub(crate) fn with_call_id(mut exception: ProxyException, call_id: &str) -> ProxyException {
    exception
        .headers
        .entry(String::from(CALL_ID_HEADER))
        .or_insert_with(|| call_id.to_owned());
    exception
}
