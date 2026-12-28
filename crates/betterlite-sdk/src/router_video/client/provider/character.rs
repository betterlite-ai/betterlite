use std::io;

use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::video_character_calls::error::CharacterProviderFailure;
use betterlite_core::api::video_character_transport::config::{
    CharacterConfig, CharacterContext, CharacterEnvironment, LookupRequest,
};
use betterlite_core::api::video_records::CharacterObject;
use betterlite_http::interactions::base::{ErrorClasses, Params, RequestHeaders, ResponseHeaders};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::video_edits::character::CharacterPart;
// ast-grep-ignore: no-long-names
use betterlite_openai::video_edits::character::transform_video_create_character_request as create;
// ast-grep-ignore: no-long-names
use betterlite_openai::video_edits::character::transform_video_get_character_request as get;
use betterlite_openai::video_edits::error::VideoEditError;
use betterlite_openai::video_edits::response::decode_character_reply;
use betterlite_openai::videos::config::{complete_url, validate_environment};

use super::Provider;
use std::io::Cursor;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CharacterError {
    #[error("{message}")]
    Response { status: u16, message: String },
    #[error(transparent)]
    Media(#[from] io::Error),
    #[error(transparent)]
    Character(#[from] VideoEditError),
    #[error(transparent)]
    Conversion(#[from] ResponseRewriteError),
}

impl CharacterProviderFailure for CharacterError {
    fn status_code(&self) -> Option<u16> {
        if let Self::Response { status, .. } = self {
            return Some(*status);
        }
        None
    }

    fn message(&self) -> String {
        self.to_string()
    }
}

impl ErrorClasses for Provider<'_> {
    type Error = CharacterError;
    fn get_error_class(
        &self,
        message: &str,
        status: u16,
        _headers: &ResponseHeaders,
    ) -> Self::Error {
        CharacterError::Response {
            status,
            message: message.to_owned(),
        }
    }
}

impl CharacterConfig for Provider<'_> {
    fn validate_environment(&self, env: CharacterEnvironment<'_>) -> RequestHeaders {
        let param = if let Some(JsonValue::Text(text)) = env.litellm_params.get("api_key") {
            Some(text.as_str())
        } else {
            None
        };
        let credentials = self.credentials(env.api_key, param);
        validate_environment(env.headers, &credentials)
    }

    fn complete_url(
        &self,
        _model: &str,
        base: Option<&str>,
        _params: &Params,
    ) -> Result<String, Self::Error> {
        Ok(complete_url(base))
    }

    fn transform_create_request(
        &self,
        name: &str,
        video: &SuppliedMedia,
        context: CharacterContext<'_>,
    ) -> Result<(String, Vec<MultipartPart>), Self::Error> {
        let mut reader = Cursor::default();
        let request = create(name, self.video(video, &mut reader), context.api_base);
        let mut parts = Vec::new();
        for part in request.files {
            parts.push(match part {
                CharacterPart::Text { field, text } => MultipartPart {
                    name: field.to_owned(),
                    file_name: None,
                    content_type: None,
                    data: text.as_bytes().to_vec(),
                },
                CharacterPart::File(source) => {
                    let file = self.file(source)?;
                    MultipartPart {
                        name: file.field,
                        file_name: file.filename,
                        content_type: file.content_type,
                        data: file.content,
                    }
                }
            });
        }
        Ok((request.url, parts))
    }

    fn transform_get_request(
        &self,
        id: &str,
        context: CharacterContext<'_>,
    ) -> Result<LookupRequest, Self::Error> {
        Ok((get(id, context.api_base)?, Vec::new()))
    }

    fn transform_create_response(
        &self,
        reply: &UpstreamResponse,
        _log: &mut LoggingState,
    ) -> Result<CharacterObject, Self::Error> {
        Ok(transcode(&decode_character_reply(&reply.body)?)?)
    }

    fn transform_get_response(
        &self,
        reply: &UpstreamResponse,
        log: &mut LoggingState,
    ) -> Result<CharacterObject, Self::Error> {
        self.transform_create_response(reply, log)
    }
}
