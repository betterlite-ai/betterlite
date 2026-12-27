mod tests;

use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_server_base::credential_headers::CREDENTIAL_HEADER_NAMES;
use betterlite_server_mcp::mcp::debug::preview::upstream::{
    BodyState, UpstreamFailure, UpstreamResponse,
};
use http::StatusCode;
use indexmap::IndexMap;

use super::capture::request;

pub(super) fn report_headers(headers: &ResponseHeaders) -> IndexMap<String, String> {
    let response_credentials = ["set-cookie", "www-authenticate", "proxy-authenticate"];
    headers
        .0
        .iter()
        .filter(|(name, _)| {
            !CREDENTIAL_HEADER_NAMES
                .iter()
                .chain(&response_credentials)
                .any(|credential| name.eq_ignore_ascii_case(credential))
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

// The SDK keeps only the head and capture record. The failure walker borrows a complete response.
pub struct Diagnostic(Option<UpstreamResponse>);

impl From<&McpHttpError> for Diagnostic {
    fn from(error: &McpHttpError) -> Self {
        let McpHttpError::Status(head) = error else {
            return Self(None);
        };
        let Ok(status) = StatusCode::from_u16(head.status) else {
            return Self(None);
        };
        let record = head.capture.as_ref();
        Self(Some(UpstreamResponse {
            status,
            headers: head.headers.clone(),
            request: record.and_then(|found| request(&found.exchange)),
            body: BodyState::NotRead,
            captured: record.map(|found| found.preview.clone()),
        }))
    }
}

impl From<&SdkError> for Diagnostic {
    fn from(error: &SdkError) -> Self {
        let SdkError::Http(source) = error else {
            return Self(None);
        };
        Self::from(source.as_ref())
    }
}

impl UpstreamFailure for Diagnostic {
    fn response(&self) -> Option<&UpstreamResponse> {
        self.0.as_ref()
    }

    fn cause(&self) -> Option<&dyn UpstreamFailure> {
        None
    }
}
