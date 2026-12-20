use std::io::Cursor;

use super::{azure, sdk::Arguments};
use crate::state::ServerState;
use betterlite_azure::resource_urls::error::ResourceUrlError;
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
use betterlite_http::proxy::{UpstreamResponse, multipart::MultipartPart};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::hosted_vllm_media::videos::HostedVllmVideoError;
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
    server: &'call ServerState,
    filename: Option<&'call str>,
    base: Option<&'call str>,
    key: Option<SecretString>,
    tag: Tag,
    azure_headers: RequestHeaders,
    version: Option<&'call str>,
}

impl<'call> Provider<'call> {
    pub(super) fn resolve(
        server: &'call ServerState,
        args: &Arguments,
        deployment: Option<&'call ChatDeployment>,
        filename: Option<&'call str>,
    ) -> Result<Self, VideoRouterError> {
        let name = args.custom_llm_provider.as_str();
        let missing = || unsupported(name, server);
        let id = name.parse().map_err(|_error| missing())?;
        let tag = get_provider_video_config(None, id).map_err(|_error| missing())?;
        let Some(tag @ (Tag::OpenAi | Tag::HostedVllm(_) | Tag::Azure)) = tag else {
            return Err(missing());
        };
        let mut key = deployment.and_then(|item| item.api_key.clone());
        let mut azure_headers = RequestHeaders::new();
        let mut version = None;
        if tag == Tag::Azure {
            let rows = &server.executor.deployments;
            let index = deployment
                .and_then(|item| rows.iter().position(|row| row.model_id == item.model_id));
            version = index
                .and_then(|slot| server.config.model_list.get(slot))
                .and_then(|row| row.litellm_params.api_version.as_deref());
            azure_headers = azure::headers(server, index, key.as_ref(), &args.extra)?;
        } else if matches!(tag, Tag::HostedVllm(_)) {
            let env = &server.shared.environment;
            key = Some(SecretString::from(resolved_api_key(key.as_ref(), env)));
        }
        Ok(Self {
            key,
            filename,
            base: deployment.map(|item| item.api_base.as_str()),
            tag,
            azure_headers,
            version,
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
    #[error(transparent)]
    Azure(#[from] ResourceUrlError),
    #[error(transparent)]
    Hosted(#[from] HostedVllmVideoError),
}

impl CharacterProviderFailure for Failure {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Upstream { status, .. } => Some(*status),
            Self::Transform(_) | Self::Upload | Self::Azure(_) | Self::Hosted(_) => None,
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
        let mut headers = environment.headers;
        if self.tag == Tag::Azure {
            headers.extend(self.azure_headers.clone());
            return headers;
        }
        let credentials = VideoCredentials {
            api_key: environment.api_key.or(self.key.as_ref()).cloned(),
            params_api_key: None,
            global_api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            environment_api_key: settings.openai_api_key.clone(),
        };
        config::validate_environment(headers, &credentials)
    }

    fn complete_url(&self, _: &str, _: Option<&str>, params: &Params) -> Result<String, Failure> {
        if self.tag == Tag::Azure {
            let settings = &self.server.config.sections.resource_sdk_settings;
            let api_version = match params.get("api_version") {
                Some(JsonValue::Text(text)) => Some(text.as_str()),
                Some(_) | None => self.version,
            };
            let fallback = settings.api_base.as_deref();
            let request = UrlRequest {
                api_base: self.base,
                fallback_api_base: fallback.or(settings.azure_api_base.as_deref()),
                api_version,
            };
            return Ok(resource_urls::complete_url(AzureResource::Video, &request)?);
        }
        if matches!(self.tag, Tag::HostedVllm(_)) {
            let env = &self.server.shared.environment;
            return Ok(videos::get_complete_url(self.base, env)?);
        }
        Ok(config::complete_url(self.base))
    }

    fn transform_create_request(
        &self,
        name: &str,
        video: &SuppliedMedia,
        ctx: CharacterContext<'_>,
    ) -> Result<(String, Vec<MultipartPart>), Failure> {
        let SuppliedMedia::Bytes(content) = video else {
            return Err(Failure::Upload);
        };
        let mut reader = Cursor::new(content);
        let stream = MediaBody::Stream {
            name: self.filename,
            reader: &mut reader,
        };
        let request = create(name, stream, ctx.api_base);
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
        ctx: CharacterContext<'_>,
    ) -> Result<LookupRequest, Failure> {
        let url = lookup(id, ctx.api_base)?;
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
