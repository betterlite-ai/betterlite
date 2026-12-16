use super::post;
use crate::api::speech_http::error::SpeechError;
use crate::operation::OperationError;
use crate::prepared::body::convert;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_context::media_config_selection::audio_transcription::{
    AudioTranscriptionConfigTag, select_transcription_config,
};
use betterlite_core::api::studio_bindings::error::StudioBindingError;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_error::envelope::WireField;
use betterlite_error::facts::ProviderErrorFacts;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::vertex_errors::map_vertex_exception;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::reasoning_models::DropParams;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::vertex_gemini_transcription::{
    error::VertexGeminiTranscriptionError, request as gemini, response as gemini_response,
};
use betterlite_vertex::vertex_interactions::mint::MintAccessToken;
use betterlite_vertex::vertex_lyria::error::VertexLyriaError;
use betterlite_vertex::vertex_recognition::{
    error::VertexRecognitionError, request as recognition, response::decode_vertex_recognition,
};
use betterlite_vertex::vertex_speech::error::VertexSpeechError;
use http::HeaderMap;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::str;
use std::time::Duration;
use url::Url;

mod speech;
mod tests;

pub struct Target {
    credentials: Option<ConfiguredCredentials>,
    project: Option<String>,
    location: Option<String>,
    api_base: Option<String>,
}

impl Target {
    fn handler_params(&self) -> Result<Object, OperationError> {
        let credentials = self.credentials.as_ref().map(|value| match value {
            ConfiguredCredentials::Text(text) => text.expose_secret().to_owned(),
            ConfiguredCredentials::Source(source) => source.document(),
        });
        convert(BTreeMap::from([
            ("vertex_credentials", credentials.as_deref()),
            ("vertex_project", self.project.as_deref()),
            ("vertex_location", self.location.as_deref()),
            ("api_base", self.api_base.as_deref()),
        ]))
    }

    #[must_use]
    pub fn resolve(
        params: VertexParams<'_>,
        settings: &VertexSettings,
        api_base: Option<&str>,
    ) -> Self {
        let credentials = params.safe_get_vertex_ai_credentials(settings);
        Self {
            credentials: credentials.cloned(),
            project: params
                .safe_get_vertex_ai_project(settings)
                .map(str::to_owned),
            location: params
                .safe_get_vertex_ai_location(settings)
                .map(str::to_owned),
            api_base: api_base.map(str::to_owned),
        }
    }
}

pub struct Audio<'call, Transport> {
    pub target: Target,
    pub transport: &'call Transport,
    pub catalog: &'call ModelCatalog,
    pub mint: &'call dyn MintAccessToken,
    pub drop: DropParams,
}

impl<'call, Transport> Audio<'call, Transport> {
    #[must_use]
    pub fn bind(
        deployment: &ChatDeployment,
        settings: &VertexSettings,
        transport: &'call Transport,
        catalog: &'call ModelCatalog,
        mint: &'call dyn MintAccessToken,
    ) -> Self {
        let credentials = deployment
            .vertex_credentials
            .clone()
            .map(ConfiguredCredentials::Text);
        let params = VertexParams {
            project: deployment.vertex_project.as_deref(),
            location: deployment.vertex_location.as_deref(),
            credentials: credentials.as_ref(),
            ai_project: None,
            ai_location: None,
            ai_credentials: None,
        };
        let base = (!deployment.api_base.is_empty()).then_some(deployment.api_base.as_str());
        Self {
            target: Target::resolve(params, settings, base),
            transport,
            catalog,
            mint,
            drop: DropParams {
                global: deployment.global_drop_params,
                request: deployment.drop_policy.drop_params.unwrap_or(false),
            },
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Headers(#[from] StudioBindingError),
    #[error(transparent)]
    Mint(#[from] CredentialCacheError),
    #[error(transparent)]
    Recognition(#[from] VertexRecognitionError),
    #[error(transparent)]
    Gemini(#[from] VertexGeminiTranscriptionError),
    #[error(transparent)]
    Speech(#[from] VertexSpeechError),
    #[error(transparent)]
    Handler(SpeechError),
    #[error(transparent)]
    Lyria(#[from] VertexLyriaError),
    #[error("the audio request could not be encoded")]
    Encode(#[from] serde_json::Error),
}

impl AudioError {
    #[must_use]
    pub fn exception(self) -> Box<ProxyException> {
        let facts = ProviderErrorFacts {
            status_code: self.status(),
            status_code_is_synthesized: false,
            message: None,
            body: None,
            headers: None,
            response: None,
            litellm_response_headers: None,
            request: None,
        };
        let text = if let Self::Operation(OperationError::Provider { response }) = &self {
            str::from_utf8(&response.body).unwrap_or_default()
        } else if let Self::Handler(SpeechError::Provider(error)) = &self {
            error.message.as_str()
        } else {
            ""
        };
        let mapped =
            map_vertex_exception(&facts, text, "vertex_ai", None).map(|class| class.metadata());
        let status = mapped
            .as_ref()
            .map_or_else(|| facts.status_code.unwrap_or(500), |meta| meta.status_code);
        let (error_type, param) = mapped.map_or((None, None), |meta| {
            (wire_text(meta.error_type), wire_text(meta.param))
        });
        Box::new(ProxyException::new(ProxyExceptionInit {
            message: format!("Vertex audio request failed with status {status}"),
            error_type: error_type.unwrap_or_default(),
            param,
            code: ExceptionCode::Status(i64::from(status)),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }))
    }

    #[must_use]
    fn status(&self) -> Option<u16> {
        match self {
            Self::Operation(OperationError::Provider { response }) => Some(response.status),
            Self::Recognition(error) => error.status_code(),
            Self::Gemini(error) => error.status_code(),
            Self::Lyria(error) => error.status(),
            Self::Handler(SpeechError::Provider(error)) => Some(error.status_code),
            Self::Operation(_)
            | Self::Url(_)
            | Self::Mint(_)
            | Self::Handler(_)
            | Self::Headers(_)
            | Self::Speech(_)
            | Self::Encode(_) => None,
        }
    }
}

fn wire_text(value: WireField) -> Option<String> {
    match value {
        WireField::Missing(_) => Some(String::from("None")),
        WireField::Text(text) => Some(text),
        WireField::Null => None,
    }
}

impl<Transport: TranscriptionTransport> Audio<'_, Transport> {
    pub async fn transcribe(
        &self,
        model: &str,
        data: &JsonObject,
        upload: &ProcessedAudioFile,
        timeout: Duration,
    ) -> Result<TranscriptionAnswer, AudioError> {
        let selected =
            select_transcription_config(model, ProviderId::VertexAi, self.catalog, self.catalog);
        let use_gemini = selected == Some(AudioTranscriptionConfigTag::VertexGemini);
        let fields: JsonObject = convert(recognition::map_openai_params(
            &convert(data)?,
            &Object::new(),
            self.drop,
        )?)?;
        let language = fields.get("language");
        let target = &self.target;
        let project = target.project.as_deref();
        let access = self.mint.mint(target.credentials.as_ref(), project).await?;
        let headers =
            recognition::validate_environment(HeaderMap::new(), &access.token, &access.project)?;
        let base = target.api_base.as_deref();
        let location = target.location.as_deref();
        let recovered = Some(access.project.as_str());
        let (url, body) = if use_gemini {
            (
                gemini::complete_url(base, location, project, recovered, model)?,
                serde_json::to_vec(&gemini::transcription_request(upload, language))?,
            )
        } else {
            (
                recognition::complete_url(base, location, project, recovered)?,
                serde_json::to_vec(&recognition::recognize_request(model, upload, language))?,
            )
        };
        let reply = post(self.transport, Url::parse(&url)?, headers, body, timeout).await?;
        decode(&reply, use_gemini)
    }
}
fn decode(reply: &UpstreamResponse, use_gemini: bool) -> Result<TranscriptionAnswer, AudioError> {
    let response = if use_gemini {
        // ast-grep-ignore: no-long-names
        let decoded = gemini_response::decode_vertex_gemini_transcription(reply)?;
        convert(decoded)?
    } else {
        convert(decode_vertex_recognition(reply)?)?
    };
    let provider_headers =
        set_provider_response_headers(&AdditionalHeaders::new(), &flatten_headers(&reply.headers));
    Ok(TranscriptionAnswer::Reply(Box::new(
        TranscriptionProviderReply {
            response,
            provider_headers,
        },
    )))
}
