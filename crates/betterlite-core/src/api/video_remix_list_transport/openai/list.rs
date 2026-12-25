use betterlite_openai::videos::VideoOptions;
use betterlite_openai::videos::list::{list_request, list_response};

use super::config_failure;
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::video_remix_list_transport::error::ConfigFailure;
use crate::api::video_remix_list_transport::records::{
    Params, VideoListQuery, VideoReply, VideoRequestContext,
};

// the url and body the list transform hands the transport, from the call's own query
pub fn transformed(
    query: VideoListQuery<'_>,
    context: VideoRequestContext<'_>,
) -> Result<(String, Params), ConfigFailure> {
    let extra: VideoOptions = query
        .extra_query
        .map(transcode)
        .transpose()
        .map_err(config_failure)?
        .unwrap_or_default();
    let (url, data) = list_request(
        context.api_base,
        query.after,
        query.limit,
        query.order,
        &extra,
    );
    Ok((url, transcode(&data).map_err(config_failure)?))
}

// the page a list reply carries
pub fn converted(reply: &VideoReply<'_>) -> Result<Params, ConfigFailure> {
    let list = list_response(&reply.raw_response.body, reply.custom_llm_provider)
        .map_err(config_failure)?;
    transcode(&list).map_err(config_failure)
}
