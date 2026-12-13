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
use betterlite_openai::xai_stt::{self, FormText, FormValue, error::XaiSttError};
use betterlite_redact::secret::Redactor;
use futures_util::stream::{self, StreamExt as _};
use http::{HeaderMap, Method};
use indexmap::IndexMap;
use std::collections::BTreeMap;
use url::Url;
use uuid::Uuid;

pub struct Audio<'call> {
    base: Option<&'call str>,
    redactor: &'call Redactor,
    client: &'call ProxiedClient,
    config: &'call Config,
    deployment: &'call ChatDeployment,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error(transparent)]
    Mistral(#[from] MistralAudioError),
    #[error(transparent)]
    Xai(#[from] XaiSttError),
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error("the {model} transcription endpoint does not support the parameters {names:?}")]
    UnsupportedParams { model: String, names: Vec<String> },
    #[error(transparent)]
    Headers(#[from] http::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

// get_optional_params_transcription validates exactly these names against the provider's list
const TRANSCRIPTION_PARAMS: [&str; 5] = [
    "language",
    "prompt",
    "response_format",
    "temperature",
    "timestamp_granularities",
];
// the proxy's own call fields never reach a provider form
const INTERNAL_CALL_FIELDS: [&str; 3] = ["litellm_call_id", "model", "user"];

// an unsupported non-default name is dropped under drop_params or refused the way UnsupportedParamsError is
fn apply_transcription_policy(
    options: &mut Object,
    model: &str,
    supported: &[&str],
    deployment: &ChatDeployment,
) -> Result<(), AudioError> {
    let drop_params =
        deployment.global_drop_params || deployment.drop_policy.drop_params == Some(true);
    let mut unsupported = Vec::new();
    for name in TRANSCRIPTION_PARAMS {
        if supported.contains(&name) || options.get(name).is_none_or(|value| value.is_null()) {
            continue;
        }
        if drop_params
            || deployment
                .drop_policy
                .additional_drop_params
                .iter()
                .any(|dropped| dropped.as_str() == name)
        {
            options.remove(name);
            continue;
        }
        unsupported.push(name.to_owned());
    }
    if unsupported.is_empty() {
        return Ok(());
    }
    Err(AudioError::UnsupportedParams {
        model: model.to_owned(),
        names: unsupported,
    })
}

impl<'call> Audio<'call> {
    #[must_use]
    pub fn bind(
        client: &'call ProxiedClient,
        redactor: &'call Redactor,
        config: &'call Config,
        deployment: &'call ChatDeployment,
    ) -> Self {
        let base = Some(deployment.api_base.as_str()).filter(|value| !value.is_empty());
        Self {
            base,
            redactor,
            client,
            config,
            deployment,
        }
    }

    #[must_use]
    pub fn failure(&self, error: &AudioError) -> Box<ProxyException> {
        let status_code = match error {
            AudioError::Mistral(source) => Some(source.status()),
            AudioError::Xai(source) => source.status_code(),
            AudioError::Operation(OperationError::Provider { response }) => Some(response.status),
            AudioError::UnsupportedParams { .. } => Some(400),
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
        let url = speech::complete_url(self.base);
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
        let base = xai_stt::stt_url(self.base, settings);
        let auth = xai_stt::authorization_headers(
            HeaderMap::new(),
            self.deployment.api_key.as_ref(),
            settings,
        )?;
        // a form can only carry extra_body as text, which LiteLLM ignores because it is not a mapping
        let extra = options
            .remove("extra_body")
            .and_then(|value| value.as_object().cloned())
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        let form = xai_stt::transcription_form(model, file, &extra, &convert(options)?);
        let body = multipart(form.fields, form.file);
        let answer = self.send(&base, auth, body).await?;
        let limit = self.client.limits.body_bytes;
        let limits = WireDecodeLimits {
            max_json_bytes: limit,
            max_event_bytes: limit,
            max_items: limit,
        };
        let reply = xai_stt::decode_xai_stt_reply(&answer, &limits)?;
        Ok((answer, convert(reply)?))
    }
    async fn voxtral(
        &self,
        model: &str,
        options: &Object,
        file: &ProcessedAudioFile,
    ) -> Result<(UpstreamResponse, TranscriptionResponse), AudioError> {
        let auth = transcription::validate_environment(
            &IndexMap::new(),
            self.deployment.api_key.as_ref(),
            &self.config.sections.mistral_resources,
        );
        let url = transcription::complete_url(self.base);
        let mapped = transcription::transcription_request(model, file, options)?;
        let fields: IndexMap<String, FormValue> = convert(mapped.form)?;
        let body = multipart(
            fields,
            MultipartPart {
                name: "file".to_owned(),
                file_name: Some(mapped.file.filename),
                content_type: Some(mapped.file.content_type),
                data: mapped.file.file_content,
            },
        );
        let answer = self
            .send(&url, header_map(&auth.into_iter().collect())?, body)
            .await?;
        let reply = transcription::decode_voxtral_transcript(&answer)?;
        Ok((answer, reply.response))
    }

    pub async fn transcribe(
        &self,
        data: &JsonObject,
        file: &ProcessedAudioFile,
    ) -> Result<TranscriptionAnswer, AudioError> {
        let mut options: Object = convert(data)?;
        for name in INTERNAL_CALL_FIELDS {
            options.remove(name);
        }
        let (answer, response) =
            if let Some(model) = self.deployment.litellm_model.strip_prefix("xai/") {
                apply_transcription_policy(
                    &mut options,
                    model,
                    xai_stt::SUPPORTED_OPENAI_PARAMS,
                    self.deployment,
                )?;
                self.grok(model, options, file).await?
            } else {
                let model = self.deployment.litellm_model.trim_start_matches("mistral/");
                apply_transcription_policy(
                    &mut options,
                    model,
                    &transcription::OPENAI_PARAMS,
                    self.deployment,
                )?;
                self.voxtral(model, &options, file).await?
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

fn multipart<P>(fields: P, file: MultipartPart) -> RequestBody
where
    P: IntoIterator<Item = (String, FormValue)>,
{
    let mut parts = Vec::new();
    for (name, field) in fields {
        let values = match field.form_text() {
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
