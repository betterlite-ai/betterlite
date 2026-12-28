use betterlite_openai::videos::status::status_response;

use super::error::{BaseLlmException, ProviderFailure, check_response, provider_failure};
use super::records::{Headers, VideoReply};
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::video_records::VideoObject;

// OpenAIVideoConfig.transform_video_status_retrieve_response: a failed reply raises, a good one is B525's object
pub fn retrieve_object(reply: &VideoReply<'_>) -> Result<VideoObject, ProviderFailure> {
    check_response(reply.raw_response)?;
    let video = status_response(&reply.raw_response.body, reply.custom_llm_provider)
        .map_err(provider_failure)?;
    transcode(&video).map_err(provider_failure)
}

// OpenAIVideoConfig.get_error_class raises BaseLLMException with the facts the converter already read
#[must_use]
pub fn error_class(message: &str, status_code: u16, headers: &Headers) -> BaseLlmException {
    BaseLlmException {
        status_code,
        message: message.to_owned(),
        headers: headers.clone(),
        status_code_is_synthesized: false,
    }
}
