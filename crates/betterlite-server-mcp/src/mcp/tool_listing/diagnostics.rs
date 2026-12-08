use super::error::Failure;
use crate::mcp::debug::preview::upstream::{
    BodyState, UpstreamFailure, UpstreamRequest, UpstreamResponse,
};
use crate::mcp::upstream_auth::failures::upstream_failure_suffix;
use crate::mcp::upstream_client::ClientError;
use betterlite_http::user_url::httpx_url::HttpxUrl;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_redact::secret::Redactor;
use http::StatusCode;

struct Diagnostic(Option<UpstreamResponse>);
impl UpstreamFailure for Diagnostic {
    fn response(&self) -> Option<&UpstreamResponse> {
        self.0.as_ref()
    }
    fn cause(&self) -> Option<&dyn UpstreamFailure> {
        None
    }
}

pub(super) fn log_failure(error: &Failure, name: &str, redactor: &Redactor) {
    let (kind, response) = match error {
        Failure::Session(SessionError::Runtime(source)) => {
            ("upstream session", response_view(source))
        }
        Failure::Session(SessionError::Stream(source)) => {
            ("upstream stream", response_view(source.source_error()))
        }
        Failure::Timeout(_) => ("timeout", None),
        Failure::Session(SessionError::Cancelled | SessionError::CleanupTimedOut) => {
            ("cancellation", None)
        }
        Failure::Connection(_) => ("connection", None),
        Failure::Client(
            ClientError::Credential { .. } | ClientError::Forbidden(_) | ClientError::Discovery(_),
        ) => return,
        Failure::Client(_) => ("client creation", None),
        Failure::Environment(_) => ("environment resolution", None),
        Failure::Auth(_) => ("credential resolution", None),
        Failure::Json(_) | Failure::Tool(_) => ("tool conversion", None),
        Failure::Session(_) => ("upstream protocol", None),
        Failure::Http(_) | Failure::UpstreamAuth(_) | Failure::ServerList(_) | Failure::Sign(_) => {
            return;
        }
    };
    let suffix = upstream_failure_suffix(&Diagnostic(response), redactor);
    tracing::warn!("Failed to get tools from server {name}: {kind}{suffix}");
}

fn response_view(error: &SdkError) -> Option<UpstreamResponse> {
    let SdkError::Http(http) = error else {
        return None;
    };
    let McpHttpError::Status(head) = http.as_ref() else {
        return None;
    };
    let request = head.capture.as_ref().and_then(|capture| {
        Some(UpstreamRequest {
            method: capture.exchange.method.to_string(),
            url: HttpxUrl::parse(capture.exchange.url.as_str()).ok()?,
            headers: capture.exchange.request_headers.clone(),
            body: BodyState::Read(capture.exchange.request_body.to_vec()),
        })
    });
    Some(UpstreamResponse {
        status: StatusCode::from_u16(head.status).ok()?,
        headers: head.headers.clone(),
        body: BodyState::NotRead,
        request,
        captured: head.capture.as_ref().map(|capture| capture.preview.clone()),
    })
}
