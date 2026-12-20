use std::io::Cursor;

use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::video_character_calls::error::CharacterProviderFailure;
use betterlite_core::api::video_character_transport::config::{
    CharacterConfig, CharacterContext, CharacterEnvironment, LookupRequest,
};
use betterlite_core::api::video_records::CharacterObject;
use betterlite_http::interactions::base::{ErrorClasses, Params, RequestHeaders, ResponseHeaders};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::video_edits::character::CharacterPart;
// ast-grep-ignore: no-long-names - shared OpenAI character request transform
use betterlite_openai::video_edits::character::transform_video_create_character_request as create;
// ast-grep-ignore: no-long-names - shared OpenAI character lookup transform
use betterlite_openai::video_edits::character::transform_video_get_character_request as lookup;
use betterlite_openai::video_edits::error::VideoEditError;
use betterlite_openai::video_edits::response::decode_character_reply;
use betterlite_openai::videos::config::{self, VideoCredentials};
use indexmap::IndexMap;

pub(super) struct Provider<'call> {
    pub(super) credentials: VideoCredentials,
    pub(super) filename: Option<&'call str>,
    pub(super) base: Option<&'call str>,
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

    fn get_error_class(
        &self,
        message: &str,
        status_code: u16,
        _headers: &ResponseHeaders,
    ) -> Failure {
        Failure::Upstream {
            status: status_code,
            message: message.to_owned(),
        }
    }
}

impl CharacterConfig for Provider<'_> {
    fn validate_environment(&self, environment: CharacterEnvironment<'_>) -> RequestHeaders {
        let mut credentials = self.credentials.clone();
        credentials.params_api_key = environment.api_key.cloned();
        config::validate_environment(environment.headers, &credentials)
    }

    fn complete_url(
        &self,
        _model: &str,
        _base: Option<&str>,
        _params: &Params,
    ) -> Result<String, Failure> {
        Ok(config::complete_url(self.base))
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
