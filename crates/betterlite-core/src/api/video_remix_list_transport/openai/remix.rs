use betterlite_openai::videos::VideoOptions;
use betterlite_openai::videos::remix::{remix_request, remix_response};

use super::config_failure;
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::video_records::VideoObject;
use crate::api::video_remix_list_transport::error::ConfigFailure;
use crate::api::video_remix_list_transport::records::{Params, VideoReply, VideoRequestContext};

// the url and body the remix transform hands the transport, from the call's own record
pub fn transformed(
    video_id: &str,
    prompt: &str,
    extra_body: Option<&Params>,
    context: VideoRequestContext<'_>,
) -> Result<(String, Params), ConfigFailure> {
    let extra: VideoOptions = extra_body
        .map(transcode)
        .transpose()
        .map_err(config_failure)?
        .unwrap_or_default();
    let (url, data) =
        remix_request(video_id, prompt, context.api_base, &extra).map_err(config_failure)?;
    Ok((url, transcode(&data).map_err(config_failure)?))
}

// the object a remix reply carries
pub fn converted(reply: &VideoReply<'_>) -> Result<VideoObject, ConfigFailure> {
    let video = remix_response(&reply.raw_response.body, reply.custom_llm_provider)
        .map_err(config_failure)?;
    transcode(&video).map_err(config_failure)
}
