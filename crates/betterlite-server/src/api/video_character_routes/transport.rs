use std::io::Cursor;

use super::sdk::invalid;
use crate::state::ServerState;
use betterlite_azure::resource_urls::{self, AzureResource, UrlRequest};
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::video_character_calls::error::{
    CharacterCallError, CharacterProviderFailure, failure,
};
use betterlite_core::api::video_character_transport::config::{
    CharacterConfig, CharacterContext, CharacterEnvironment, LookupRequest,
};
use betterlite_core::api::video_records::CharacterObject;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_selection::error::VideoSelectionError;
use betterlite_core::api::video_selection::{VideoConfigTag as Tag, get_provider_video_config};
use betterlite_http::interactions::base::{ErrorClasses, Params, RequestHeaders, ResponseHeaders};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::hosted_vllm_media::{resolved_api_key, videos};
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::video_edits::character::CharacterPart;
use secrecy::SecretString;
// ast-grep-ignore: no-long-names - shared OpenAI character request transform
use betterlite_openai::video_edits::character::transform_video_create_character_request as create;
// ast-grep-ignore: no-long-names - shared OpenAI character lookup transform
use betterlite_openai::video_edits::character::transform_video_get_character_request as lookup;
use betterlite_openai::video_edits::error::VideoEditError;
use betterlite_openai::video_edits::response::decode_character_reply;
use betterlite_openai::videos::config::{self, VideoCredentials};
use indexmap::IndexMap;

pub(super) struct Provider<'call> {
    key: Option<SecretString>,
    server: &'call ServerState,
    filename: Option<&'call str>,
    url: String,
    azure: bool,
}

impl<'call> Provider<'call> {
    pub(super) fn resolve(
        server: &'call ServerState,
        name: &str,
        deployment: Option<&ChatDeployment>,
        filename: Option<&'call str>,
    ) -> Result<Self, VideoRouterError> {
        let settings = &server.config.sections.resource_sdk_settings;
        let env = &server.shared.environment;
        let base = deployment.map(|item| item.api_base.as_str());
        let mut key = deployment.and_then(|item| item.api_key.clone());
        let missing = || unsupported(name, server);
        let id = name.parse::<ProviderId>().map_err(|_error| missing())?;
        let tag = get_provider_video_config(None, id).map_err(|_error| missing())?;
        let (url, azure) = match tag {
            Some(Tag::OpenAi) => (config::complete_url(base), false),
            Some(Tag::HostedVllm(_)) => {
                key = Some(SecretString::from(resolved_api_key(key.as_ref(), env)));
                let url = videos::get_complete_url(base, env)
                    .map_err(|error| invalid(&error.to_string()))?;
                (url, false)
            }
            Some(Tag::Azure) => {
                let fallback = settings.api_base.as_deref();
                let request = UrlRequest {
                    api_base: base,
                    fallback_api_base: fallback.or(settings.azure_api_base.as_deref()),
                    api_version: None,
                };
                let url = resource_urls::complete_url(AzureResource::Video, &request)
                    .map_err(|error| invalid(&error.to_string()))?;
                (url, true)
            }
            None | Some(Tag::Gemini | Tag::VertexAi | Tag::RunwayMl | Tag::FalAi) => {
                return Err(missing());
            }
        };
        Ok(Self {
            key,
            filename,
            url,
            azure,
            server,
        })
    }
}

fn unsupported(name: &str, server: &ServerState) -> VideoRouterError {
    let source = VideoSelectionError::Unavailable {
        provider: name.to_owned(),
    };
    let error = CharacterCallError::Selection(source);
    let mapped = failure(error, name, &server.executor.redactor);
    VideoRouterError::Mapped {
        class: mapped.class,
        message: mapped.error.to_string(),
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("{message}")]
    Upstream { status: u16, message: String },
    #[error(transparent)]
    Transform(#[from] VideoEditError),
    #[error("video must be an uploaded file")]
    Upload,
}

impl CharacterProviderFailure for Failure {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Upstream { status, .. } => Some(*status),
            Self::Transform(_) | Self::Upload => None,
        }
    }

    fn message(&self) -> String {
        self.to_string()
    }
}

impl ErrorClasses for Provider<'_> {
    type Error = Failure;

    fn get_error_class(&self, text: &str, status: u16, _headers: &ResponseHeaders) -> Failure {
        Failure::Upstream {
            status,
            message: text.to_owned(),
        }
    }
}

impl CharacterConfig for Provider<'_> {
    fn validate_environment(&self, environment: CharacterEnvironment<'_>) -> RequestHeaders {
        let settings = &self.server.config.sections.resource_sdk_settings;
        let api_key = environment.api_key.or(self.key.as_ref());
        let mut headers = environment.headers;
        if self.azure {
            let azure_key = api_key
                .or(settings.api_key.as_ref())
                .or(settings.azure_key.as_ref())
                .or(settings.azure_openai_api_key.as_ref())
                .or(settings.azure_api_key.as_ref());
            if let Some(key) = azure_key {
                headers.insert("api-key".to_owned(), key.clone());
            }
            return headers;
        }
        let credentials = VideoCredentials {
            api_key: api_key.cloned(),
            params_api_key: None,
            global_api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            environment_api_key: settings.openai_api_key.clone(),
        };
        config::validate_environment(headers, &credentials)
    }

    fn complete_url(
        &self,
        _model: &str,
        _base: Option<&str>,
        _params: &Params,
    ) -> Result<String, Failure> {
        Ok(self.url.clone())
    }

    fn transform_create_request(
        &self,
        name: &str,
        video: &SuppliedMedia,
        context: CharacterContext<'_>,
    ) -> Result<(String, Vec<MultipartPart>), Failure> {
        let SuppliedMedia::Bytes(content) = video else {
            return Err(Failure::Upload);
        };
        let mut reader = Cursor::new(content);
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
                    data: content.clone(),
                },
            })
            .collect();
        Ok((request.url, parts))
    }

    fn transform_get_request(
        &self,
        id: &str,
        context: CharacterContext<'_>,
    ) -> Result<LookupRequest, Failure> {
        let url = lookup(id, context.api_base)?;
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
