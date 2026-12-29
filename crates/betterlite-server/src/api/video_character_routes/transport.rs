use std::{error::Error, io::Cursor};

use super::{azure, sdk::Arguments};
use crate::state::ServerState;
use betterlite_azure::resource_urls::{self, AzureResource, UrlRequest, error::ResourceUrlError};
use betterlite_config::types::LiteLlmParams;
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::video_character_calls::error::{
    CharacterCallError, CharacterHandlerFailure, CharacterProviderFailure, failure,
};
use betterlite_core::api::video_character_transport::config::{
    CharacterConfig, CharacterContext as Context, CharacterEnvironment, LookupRequest,
};
use betterlite_core::api::video_records::CharacterObject;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_selection::error::VideoSelectionError;
use betterlite_core::api::video_selection::{VideoConfigTag as Tag, get_provider_video_config};
use betterlite_http::interactions::base::{ErrorClasses, Params, RequestHeaders, ResponseHeaders};
use betterlite_http::proxy::{UpstreamResponse, multipart::MultipartPart};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Extra;
use betterlite_openai::hosted_vllm_media::videos::HostedVllmVideoError;
use betterlite_openai::hosted_vllm_media::{resolved_api_key, videos};
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::video_edits::character::CharacterPart;
use secrecy::{ExposeSecret as _, SecretString};
// ast-grep-ignore: no-long-names - shared OpenAI character request transform
use betterlite_openai::video_edits::character::transform_video_create_character_request as create;
// ast-grep-ignore: no-long-names - shared OpenAI character lookup transform
use betterlite_openai::video_edits::character::transform_video_get_character_request as lookup;
use betterlite_openai::video_edits::{error::VideoEditError, response::decode_character_reply};
use betterlite_openai::videos::config::{self, VideoCredentials};
use indexmap::IndexMap;

enum Backend<'call> {
    OpenAi(Option<SecretString>),
    Hosted(SecretString),
    Azure(Box<azure::Prepared>, Option<&'call str>),
}

pub(super) struct Provider<'call> {
    server: &'call ServerState,
    filename: Option<&'call str>,
    pub(super) base: Option<String>,
    backend: Backend<'call>,
}

impl<'call> Provider<'call> {
    pub(super) async fn resolve(
        server: &'call ServerState,
        args: &mut Arguments,
        (name, deployment, index): (&str, Option<&str>, Option<usize>),
        filename: Option<&'call str>,
    ) -> Result<Self, VideoRouterError> {
        let id = name.parse().map_err(|error| failed(server, name, error))?;
        let (key, base) = if deployment.is_some() {
            (args.api_key.take(), args.api_base.take())
        } else {
            (None, None)
        };
        let backend = match get_provider_video_config(None, id) {
            Ok(Some(Tag::OpenAi)) => Backend::OpenAi(key),
            Ok(Some(Tag::HostedVllm(_))) => {
                let key_text = resolved_api_key(key.as_ref(), &server.shared.environment);
                Backend::Hosted(SecretString::from(key_text))
            }
            Ok(Some(Tag::Azure)) => {
                let azure_key = key.or_else(|| args.api_key.take());
                azure_backend(server, index, azure_key, base.clone(), &args.extra).await?
            }
            Ok(Some(Tag::Gemini | Tag::VertexAi | Tag::RunwayMl | Tag::FalAi) | None) => {
                let source = VideoSelectionError::Unavailable {
                    provider: name.to_owned(),
                };
                return Err(failed(server, name, source));
            }
            Err(error) => return Err(failed(server, name, error)),
        };
        Ok(Self {
            server,
            filename,
            base,
            backend,
        })
    }
}

// The selected attempt carries the live destination without chat's OpenAI defaults.
async fn azure_backend<'call>(
    server: &'call ServerState,
    index: Option<usize>,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    extra: &Extra,
) -> Result<Backend<'call>, VideoRouterError> {
    let version = index
        .and_then(|slot| server.config.model_list.get(slot))
        .and_then(|row| row.litellm_params.api_version.as_deref());
    let params = LiteLlmParams {
        api_key,
        api_base,
        model: None,
        api_version: None,
        timeout: None,
        ssl_verify: None,
        stream_timeout: None,
        max_retries: None,
        rpm: None,
        tpm: None,
        weight: None,
    };
    let prepared = azure::prepare(server, index, Some(&params), extra).await?;
    Ok(Backend::Azure(Box::new(prepared), version))
}

pub(super) fn failed<E>(server: &ServerState, name: &str, source: E) -> VideoRouterError
where
    E: Error + Send + Sync + 'static,
{
    let error = CharacterCallError::Handler(CharacterHandlerFailure {
        status_code: None,
        message: source.to_string(),
        source: Box::new(source),
    });
    let mapped = failure(error, name, &server.executor.redactor);
    VideoRouterError::Mapped {
        class: mapped.class,
        message: mapped.error.to_string(),
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("{1}")]
    Upstream(u16, String),
    #[error(transparent)]
    Transform(#[from] VideoEditError),
    #[error("video must be an uploaded file")]
    Upload,
    #[error(transparent)]
    Azure(#[from] ResourceUrlError),
    #[error(transparent)]
    Hosted(#[from] HostedVllmVideoError),
}

impl CharacterProviderFailure for Failure {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Upstream(status, _) => Some(*status),
            Self::Transform(_) | Self::Upload | Self::Azure(_) | Self::Hosted(_) => None,
        }
    }

    fn message(&self) -> String {
        self.to_string()
    }
}

impl ErrorClasses for Provider<'_> {
    type Error = Failure;

    fn get_error_class(&self, message: &str, status_code: u16, _: &ResponseHeaders) -> Failure {
        Failure::Upstream(status_code, message.to_owned())
    }
}

impl CharacterConfig for Provider<'_> {
    fn validate_environment(&self, environment: CharacterEnvironment<'_>) -> RequestHeaders {
        let settings = &self.server.config.sections.resource_sdk_settings;
        let mut headers = environment.headers;
        let key = match &self.backend {
            Backend::Azure(prepared, _) => {
                headers.extend(prepared.headers.clone());
                return headers;
            }
            Backend::OpenAi(key) => key.as_ref(),
            Backend::Hosted(key) => Some(key),
        };
        let credentials = VideoCredentials {
            api_key: environment.api_key.or(key).cloned(),
            params_api_key: None,
            global_api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            environment_api_key: settings.openai_api_key.clone(),
        };
        config::validate_environment(headers, &credentials)
    }

    fn complete_url(
        &self,
        _: &str,
        _: Option<&str>,
        litellm_params: &Params,
    ) -> Result<String, Failure> {
        let env = &self.server.shared.environment;
        let base = self.base.as_deref();
        let (prepared, version) = match &self.backend {
            Backend::Azure(prepared, version) => (prepared, *version),
            Backend::OpenAi(_) => return Ok(config::complete_url(base)),
            Backend::Hosted(_) => return Ok(videos::get_complete_url(base, env)?),
        };
        let api_version = match litellm_params.get("api_version") {
            Some(JsonValue::Text(text)) => Some(text.as_str()),
            Some(_) | None => version,
        };
        let request = UrlRequest {
            api_base: prepared.api_base.as_ref().map(SecretString::expose_secret),
            fallback_api_base: None,
            api_version,
        };
        Ok(resource_urls::complete_url(AzureResource::Video, &request)?)
    }

    fn transform_create_request(
        &self,
        name: &str,
        video: &SuppliedMedia,
        context: Context<'_>,
    ) -> Result<(String, Vec<MultipartPart>), Failure> {
        let SuppliedMedia::Bytes(bytes) = video else {
            return Err(Failure::Upload);
        };
        let mut reader = Cursor::new(bytes);
        let stream = MediaBody::Stream {
            name: self.filename,
            reader: &mut reader,
        };
        let request = create(name, stream, context.api_base);
        let parts = request
            .files
            .into_iter()
            .map(|part| match part {
                CharacterPart::Text { field, text } => MultipartPart {
                    name: field.to_owned(),
                    file_name: None,
                    content_type: None,
                    data: text.as_bytes().to_vec(),
                },
                CharacterPart::File(file) => MultipartPart {
                    name: file.field,
                    file_name: Some(file.filename),
                    content_type: Some(file.content_type.to_owned()),
                    data: bytes.clone(),
                },
            })
            .collect();
        Ok((request.url, parts))
    }

    fn transform_get_request(
        &self,
        character_id: &str,
        context: Context<'_>,
    ) -> Result<LookupRequest, Failure> {
        let url = lookup(character_id, context.api_base)?;
        Ok((url, Vec::new()))
    }

    fn transform_create_response(
        &self,
        reply: &UpstreamResponse,
        _logging: &mut LoggingState,
    ) -> Result<CharacterObject, Failure> {
        let answer = decode_character_reply(&reply.body)?;
        Ok(CharacterObject {
            id: answer.id,
            object: answer.object,
            created_at: answer.created_at,
            name: answer.name,
            hidden_params: IndexMap::new(),
        })
    }

    fn transform_get_response(
        &self,
        reply: &UpstreamResponse,
        logging: &mut LoggingState,
    ) -> Result<CharacterObject, Failure> {
        self.transform_create_response(reply, logging)
    }
}
