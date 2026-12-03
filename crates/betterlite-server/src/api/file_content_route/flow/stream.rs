use std::sync::Arc;

use axum::response::Response;
use betterlite_core::api::file_content_route::merge_stream_headers;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio_util::task::TaskTracker;

use super::super::ports::StreamedReply;
use super::super::pump::ContentPump;
use super::super::reply::stream_response;
use super::super::state::FileContentState;
use crate::api::vector_file_resolution::Caller;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};

// get_streaming_file_content_response: the provider's headers, then the custom ones, in a 200 stream
pub(super) fn streamed_response<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    data: JsonObject,
    reply: StreamedReply,
    tasks: &TaskTracker,
) -> Response {
    let key = KeyHeaderView::from_key(caller.auth).unwrap_or_default();
    let input = CustomHeadersInput {
        model_region: key.allowed_model_region.clone(),
        key,
        call_id: None,
        model_id: Some(reply.hidden.model_id.clone()),
        cache_key: Some(reply.hidden.cache_key.clone()),
        api_base: Some(reply.hidden.api_base.clone()),
        version: Some(state.version.clone()),
        response_cost: None,
        hidden_params: JsonMap::new(),
        fastest_batch: None,
        request_data: JsonMap::new(),
        timeout: None,
        logging: None,
        read_timing_from_logging: true,
        extra: Vec::new(),
    };
    let custom = custom_headers(&input, state.detailed_timing);
    let headers = merge_stream_headers(&reply.headers, &custom);
    let pump = ContentPump::new(
        reply.response,
        Arc::clone(&state.hooks),
        data,
        caller.auth.clone(),
        tasks.clone(),
    );
    stream_response(headers, pump.body())
}
