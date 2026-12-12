use crate::operation::{OperationError, success};
use crate::prepared::body::convert;
use betterlite_config::types::Config;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::envelope::WireField;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::api::transcription_contract::TranscriptionResponse;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::mistral_audio::{error::MistralAudioError, speech, transcription};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_openai::xai_stt::{self, FormText, error::XaiSttError};
use betterlite_redact::secret::Redactor;
use futures_util::stream::{self, StreamExt as _};
use http::{HeaderMap, Method};
use indexmap::IndexMap;
use std::collections::BTreeMap;
use url::Url;
use uuid::Uuid;

pub struct Audio<'call> {
    pub redactor: &'call Redactor,
    pub client: &'call ProxiedClient,
    pub config: &'call Config,
    pub deployment: &'call ChatDeployment,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error(transparent)]
    Mistral(#[from] MistralAudioError),
    #[error(transparent)]
    Xai(#[from] XaiSttError),
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Headers(#[from] http::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Audio<'_> {
    #[must_use]
    pub fn failure(&self, error: &AudioError) -> Box<ProxyException> {
        let status_code = match error {
            AudioError::Mistral(source) => Some(source.status()),
            AudioError::Xai(source) => source.status_code(),
            AudioError::Operation(OperationError::Provider { response }) => Some(response.status),
            AudioError::Operation(_)
            | AudioError::Headers(_)
            | AudioError::Url(_)
            | AudioError::Json(_) => None,
        };
        let (slug, model) = self
            .deployment
            .litellm_model
            .split_once('/')
            .unwrap_or_default();
        let raw = RawException {
            model: model.to_owned(),
            custom_llm_provider: slug.to_owned(),
            error_str: error.to_string(),
            status_code,
            status_code_is_synthesized: false,
            message: None,
            body: None,
            exception_type: String::new(),
        };
        let metadata = dispatch(&DispatchInput::Raw(Box::new(raw)), self.redactor).metadata();
        let field = |value| match value {
            WireField::Text(text) => Some(text),
            WireField::Null => None,
            WireField::Missing(_) => Some("None".to_owned()),
        };
        Box::new(ProxyException::new(ProxyExceptionInit {
            message: error.to_string(),
            error_type: field(metadata.error_type).unwrap_or_default(),
            param: field(metadata.param),
            code: ExceptionCode::Status(i64::from(metadata.status_code)),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }))
    }

    async fn send(
        &self,
        url: &str,
        mut headers: HeaderMap,
        body: RequestBody,
    ) -> Result<UpstreamResponse, AudioError> {
        if let Some(auth) = headers.get_mut("authorization") {
            auth.set_sensitive(true);
        }
        let request = OutboundRequest {
            method: Method::POST,
            url: Url::parse(url)?,
            headers,
            body,
            query: Vec::new(),
            deadline: self.deployment.timeout,
        };
        let reply = TranscriptionTransport::send(self.client, request)
            .await
            .map_err(OperationError::from)?;
        Ok(success(reply)?)
    }

    pub async fn speak(&self, request: SpeechRequest<'_>) -> Result<SpeechResponse, AudioError> {
        let options = convert(request.options)?;
        let voice = SpeechVoice::Name(request.voice.to_owned());
        let (id, params) = speech::map_openai_params(&options, Some(&voice), &Object::new());
        let data = speech::request_body(request.model, request.input, id.as_deref(), &params);
        let auth = speech::validate_environment(
            &request.options.extra_headers,
            self.deployment.api_key.as_ref(),
            &self.config.sections.mistral_resources,
        )?;
        let url = speech::complete_url(
            Some(self.deployment.api_base.as_str()).filter(|value| !value.is_empty()),
        );
        let body = RequestBody::Json(serde_json::to_vec(&data.dict_body)?);
        let answer = self
            .send(&url, header_map(&auth.into_iter().collect())?, body)
            .await?;
        let binary = speech::decode_voxtral_reply(&data, &answer)?;
        let projection = set_provider_response_headers(&AdditionalHeaders::new(), &binary.headers);
        Ok(SpeechResponse {
            status: binary.status,
            content_type: binary.headers.get("content-type").cloned(),
            headers: binary.headers,
            additional_headers: projection.additional_headers,
            body: stream::iter([Ok(binary.body)]).boxed(),
        })
    }

    async fn grok(
        &self,
        model: &str,
        mut options: Object,
        file: &ProcessedAudioFile,
    ) -> Result<(UpstreamResponse, TranscriptionResponse), AudioError> {
        let settings = &self.config.sections.xai_identity;
        let base = xai_stt::stt_url(
            Some(self.deployment.api_base.as_str()).filter(|value| !value.is_empty()),
            settings,
        );
        let auth = xai_stt::authorization_headers(
            HeaderMap::new(),
            self.deployment.api_key.as_ref(),
            settings,
        )?;
        let extra = options
            .remove("extra_body")
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        let form = xai_stt::transcription_form(model, file, &extra, &convert(options)?);
        let pairs = form
            .fields
            .into_iter()
            .map(|(name, value)| (name, value.form_text()));
        let answer = self.send(&base, auth, multipart(pairs, form.file)).await?;
        let limit = self.client.limits.body_bytes;
        let limits = WireDecodeLimits {
            max_json_bytes: limit,
            max_event_bytes: limit,
            max_items: limit,
        };
        let reply = xai_stt::decode_xai_stt_reply(&answer, &limits)?;
        Ok((answer, convert(reply)?))
    }
    pub async fn transcribe(
        &self,
        data: &JsonObject,
        file: &ProcessedAudioFile,
    ) -> Result<TranscriptionAnswer, AudioError> {
        let mut options: Object = convert(data)?;
        options.remove("user");
        let (answer, response) =
            if let Some(model) = self.deployment.litellm_model.strip_prefix("xai/") {
                self.grok(model, options, file).await?
            } else {
                let model = self.deployment.litellm_model.trim_start_matches("mistral/");
                let auth = transcription::validate_environment(
                    &IndexMap::new(),
                    self.deployment.api_key.as_ref(),
                    &self.config.sections.mistral_resources,
                );
                let url = transcription::complete_url(
                    Some(self.deployment.api_base.as_str()).filter(|value| !value.is_empty()),
                );
                let mapped = transcription::transcription_request(model, file, &options)?;
                let body = voxtral_body(mapped);
                let answer = self
                    .send(&url, header_map(&auth.into_iter().collect())?, body)
                    .await?;
                let reply = transcription::decode_voxtral_transcript(&answer)?;
                (answer, reply.response)
            };
        let provider_headers = set_provider_response_headers(
            &AdditionalHeaders::new(),
            &flatten_headers(&answer.headers),
        );
        Ok(TranscriptionAnswer::Reply(Box::new(
            TranscriptionProviderReply {
                response,
                provider_headers,
            },
        )))
    }
}

fn voxtral_body(request: transcription::TranscriptionRequest) -> RequestBody {
    let pairs = request.form.into_iter().map(|(name, value)| {
        let text = if let Some(items) = value.as_array() {
            FormText::Repeated(
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect(),
            )
        } else {
            FormText::Scalar(
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned),
            )
        };
        (name, text)
    });
    let file = MultipartPart {
        name: "file".to_owned(),
        file_name: Some(request.file.filename),
        content_type: Some(request.file.content_type),
        data: request.file.file_content,
    };
    multipart(pairs, file)
}

fn multipart<P: Iterator<Item = (String, FormText)>>(
    fields: P,
    file: MultipartPart,
) -> RequestBody {
    let mut parts = Vec::new();
    for (name, field) in fields {
        let values = match field {
            FormText::Scalar(text) => vec![text],
            FormText::Repeated(values) => values,
        };
        for value in values {
            parts.push(MultipartPart {
                name: name.clone(),
                file_name: None,
                content_type: None,
                data: value.into_bytes(),
            });
        }
    }
    parts.push(file);
    RequestBody::Multipart {
        boundary: Uuid::new_v4().simple().to_string(),
        parts,
    }
}
