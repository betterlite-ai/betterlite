use betterlite_http::user_url::httpx_url::HttpxUrl;
use betterlite_mcp::client::http_transport::capture::Exchange;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use http::{HeaderMap, StatusCode};

use super::{BodyState, UpstreamFailure, UpstreamRequest, UpstreamResponse};

// The MCP HTTP transport's response head and the exchange it recorded, as mcp_debug reads an httpx response and its request
#[must_use]
pub fn exchange_response(
    status: u16,
    headers: &HeaderMap,
    exchange: Option<&Exchange>,
    captured: Option<String>,
) -> Option<UpstreamResponse> {
    let request = exchange.and_then(|sent| {
        Some(UpstreamRequest {
            method: sent.method.to_string(),
            url: HttpxUrl::parse(sent.url.as_str()).ok()?,
            headers: sent.request_headers.clone(),
            body: BodyState::Read(sent.request_body.to_vec()),
        })
    });
    Some(UpstreamResponse {
        status: StatusCode::from_u16(status).ok()?,
        headers: headers.clone(),
        body: BodyState::NotRead,
        request,
        captured,
    })
}

// httpx's HTTPStatusError carries the response; the transport's other failures never got one
impl UpstreamFailure for McpHttpError {
    fn response(&self) -> Option<UpstreamResponse> {
        let Self::Status(head) = self else {
            return None;
        };
        let record = head.capture.as_ref();
        exchange_response(
            head.status,
            &head.headers,
            record.map(|captured| &captured.exchange),
            record.map(|captured| captured.preview.clone()),
        )
    }

    fn cause(&self) -> Option<&dyn UpstreamFailure> {
        None
    }
}

impl UpstreamFailure for SdkError {
    fn response(&self) -> Option<UpstreamResponse> {
        None
    }

    fn cause(&self) -> Option<&dyn UpstreamFailure> {
        let Self::Http(http) = self else {
            return None;
        };
        let transport: &McpHttpError = http;
        Some(transport)
    }
}
