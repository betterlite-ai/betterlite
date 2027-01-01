mod form;
mod policy;

use crate::operation::{OperationError, success};
use crate::prepared::body::convert;
use betterlite_config::types::Config;
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::envelope::WireField;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::call_helpers::drop_params::normalize_drop_params;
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
use betterlite_openai::xai_stt::{self, FormValue, error::XaiSttError};
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::{error::SecretLookupError, live::LiveSecrets};
use futures_util::stream::{self, StreamExt as _};
use http::{HeaderMap, Method};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use url::Url;

pub struct Audio<'call> {
    base: Option<&'call str>,
    redactor: &'call Redactor,
    client: &'call ProxiedClient,
    config: &'call Config,
    deployment: &'call ChatDeployment,
    secrets: &'call LiveSecrets,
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
    #[error("{name} could not be read through the secret lookup")]
    Secret {
        name: &'static str,
        source: SecretLookupError,
    },
}

impl<'call> Audio<'call> {
    #[must_use]
    pub fn bind(
        client: &'call ProxiedClient,
        redactor: &'call Redactor,
        config: &'call Config,
        deployment: &'call ChatDeployment,
        secrets: &'call LiveSecrets,
    ) -> Self {
        let base = Some(deployment.api_base.as_str()).filter(|value| !value.is_empty());
        Self {
            base,
            redactor,
            client,
            config,
            deployment,
            secrets,
        }
    }

    #[must_use]
    pub fn failure(&self, error: &AudioError) -> Box<ProxyException> {
        let status_code = match error {
            AudioError::Mistral(source) => Some(source.status()),
            AudioError::Xai(source) => source.status_code(),
            AudioError::Operation(OperationError::Provider { response }) => Some(response.status),
            AudioError::UnsupportedParams { .. } => Some(400),
            AudioError::Secret { .. } => Some(500),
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

    // get_secret_str, asked only when the call still has no value; the error names the variable only
    async fn fallback(
        &self,
        held: bool,
        name: &'static str,
    ) -> Result<Option<SecretString>, AudioError> {
        if held {
            return Ok(None);
        }
        let read = self.secrets.secret_str(name).await;
        read.map_err(|source| AudioError::Secret { name, source })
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
        let options: Object = convert(request.options)?;
        let voice = SpeechVoice::Name(request.voice.to_owned());
        // no speech option carries a provider-only ref_audio yet; the audio route refuses one before this call
        let provider_kwargs = Object::new();
        let (id, params) = speech::map_openai_params(&options, Some(&voice), &provider_kwargs);
        let data = speech::request_body(request.model, request.input, id.as_deref(), &params);
        // the speech config's `api_key or` skips an empty key
        let given = self.deployment.api_key.as_ref();
        let key = given.filter(|text| !text.expose_secret().is_empty());
        let mut settings = self.config.sections.mistral_resources.clone();
        settings.api_key = self.fallback(key.is_some(), "MISTRAL_API_KEY").await?;
        let auth = speech::validate_environment(&request.options.extra_headers, key, &settings)?;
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
        let key = self.deployment.api_key.as_ref();
        let mut settings = self.config.sections.xai_identity.clone();
        // validate_environment raises on a missing key before get_complete_url reads the base
        let held = key.is_some() || settings.xai_key.is_some();
        settings.environment_key = self.fallback(held, "XAI_API_KEY").await?;
        let auth = xai_stt::authorization_headers(HeaderMap::new(), key, &settings)?;
        let base = self.fallback(self.base.is_some(), "XAI_API_BASE").await?;
        settings.api_base = base.map(|text| text.expose_secret().to_owned());
        let url = xai_stt::stt_url(self.base, &settings);
        // a form can only carry extra_body as text, which LiteLLM ignores because it is not a mapping
        let extra = options
            .remove("extra_body")
            .and_then(|value| value.as_object().cloned())
            .map(convert::<_, IndexMap<String, FormValue>>)
            .transpose()?
            .unwrap_or_default();
        let mut direct: IndexMap<String, FormValue> = convert(options)?;
        direct.sort_by_key(|name, _| xai_stt::SUPPORTED_OPENAI_PARAMS.contains(&name.as_str()));
        let form = xai_stt::transcription_form(model, file, &extra, &direct);
        let body = form::multipart(form.fields, form.file);
        let answer = self.send(&url, auth, body).await?;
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
        // the transcription config reads MISTRAL_API_KEY only when the key is None, so an empty one is kept
        let key = self.deployment.api_key.as_ref();
        let mut settings = self.config.sections.mistral_resources.clone();
        settings.api_key = self.fallback(key.is_some(), "MISTRAL_API_KEY").await?;
        let auth = transcription::validate_environment(&IndexMap::new(), key, &settings);
        let url = transcription::complete_url(self.base);
        let mapped = transcription::transcription_request(model, file, options)?;
        let body = form::voxtral(mapped)?;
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
        let call_drop = normalize_drop_params(data.get("drop_params"));
        let mut options: Object = convert(data)?;
        policy::strip_call_fields(&mut options);
        // the five transcription names still need the provider check; every other owned kwarg is the proxy's own
        options.retain(|name, _| {
            policy::TRANSCRIPTION_PARAMS.contains(&name.as_str()) || !is_litellm_owned_kwarg(name)
        });
        let deployment = self.deployment;
        let mut validate =
            |model, supported| policy::apply(&mut options, model, supported, deployment, call_drop);
        let (answer, mut response) =
            if let Some(model) = deployment.litellm_model.strip_prefix("xai/") {
                validate(model, xai_stt::SUPPORTED_OPENAI_PARAMS)?;
                self.grok(model, options, file).await?
            } else {
                let model = deployment.litellm_model.trim_start_matches("mistral/");
                validate(model, &transcription::OPENAI_PARAMS)?;
                self.voxtral(model, &options, file).await?
            };
        response
            .extra
            .entry("usage")
            .or_insert_with(Default::default);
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
