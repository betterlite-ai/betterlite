use std::sync::{Mutex, PoisonError};

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::stream::BodyStream;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_logging::callback_logger::event::UpstreamRequest;
use betterlite_logging::logging_state::LoggingState;

// pre_call's record of the request as it goes out, written before the send so a call that fails upstream still has it
pub fn record_request(logging: Option<&Mutex<LoggingState>>, request: &OutboundRequest) {
    let Some(state) = logging else {
        return;
    };
    let body = match &request.body {
        RequestBody::Json(data) | RequestBody::Bytes { data, .. } => data.clone(),
        // a messages request always sends JSON, so these two never reach a messages exchange
        RequestBody::Empty | RequestBody::Multipart { .. } => Vec::new(),
    };
    let sent = UpstreamRequest {
        url: request.url.clone(),
        headers: request.headers.clone(),
        body,
    };
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upstream_request = Some(sent);
}

// model_call_details["httpx_response"]: the reply LiteLLM keeps on the logging object once the provider answered
pub fn record_response(logging: Option<&Mutex<LoggingState>>, response: UpstreamResponse) {
    if let Some(state) = logging {
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .httpx_response = Some(response);
    }
}

// LiteLLM keeps the streaming httpx response before its body is read, so the state gets the status and headers and the caller the body
#[must_use]
pub fn recorded_body_stream(
    logging: Option<&Mutex<LoggingState>>,
    response: StreamResponse,
) -> BodyStream {
    let head = UpstreamResponse {
        status: response.response.status().as_u16(),
        headers: response.response.headers().clone(),
        body: Vec::new(),
    };
    record_response(logging, head);
    response.body_stream()
}
