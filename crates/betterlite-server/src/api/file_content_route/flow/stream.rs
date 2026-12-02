use axum::response::Response;
use betterlite_core::api::file_content_route::merge_stream_headers;
use betterlite_models::model_registration::JsonObject;

use super::super::ports::StreamedReply;
use super::super::pump::ContentPump;
use super::super::reply::stream_response;
use super::super::state::{Caller, FileContentState};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};

// get_streaming_file_content_response: the provider's headers, then the custom ones, in a 200 stream
pub(super) fn streamed_response<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: JsonObject,
    reply: StreamedReply,
) -> Response {
    let key = KeyHeaderView::from_key(caller.auth).unwrap_or_default();
    let input = CustomHeadersInput {
        model_id: Some(reply.hidden.model_id.clone()),
        cache_key: Some(reply.hidden.cache_key.clone()),
        api_base: Some(reply.hidden.api_base.clone()),
        version: Some(state.version.clone()),
        model_region: key.allowed_model_region.clone(),
        key,
        ..CustomHeadersInput::default()
    };
    let custom = custom_headers(&input, state.detailed_timing);
    let headers = merge_stream_headers(&reply.headers, &custom);
    let pump = ContentPump::new(
        reply.response,
        state.hooks.clone(),
        data,
        caller.auth.clone(),
    );
    stream_response(headers, pump.body())
}
