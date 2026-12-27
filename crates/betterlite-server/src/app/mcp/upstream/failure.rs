mod tests;
use super::UpstreamBuildError;
use super::capture::request;
use crate::server::error::ChatCallsError;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_openai::request::is_credential_header;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_server_base::credential_headers::CREDENTIAL_HEADER_NAMES;
use betterlite_server_mcp::mcp::debug::preview::upstream::{
    BodyState, UpstreamFailure, UpstreamResponse,
};
use http::StatusCode;
use indexmap::IndexMap;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(super) enum ServiceInitError {
    #[error("{0}")]
    Upstream(#[from] Arc<UpstreamBuildError>),
    #[error("{0}")]
    Chat(#[from] Arc<ChatCallsError>),
}

pub(super) fn report_headers(headers: &ResponseHeaders) -> IndexMap<String, String> {
    headers
        .0
        .iter()
        .filter(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            let bare = lower.trim_start_matches("llm_provider-");
            !is_unsafe_header_name(bare)
                && !is_credential_header(bare)
                && bare != "www-authenticate"
                && !CREDENTIAL_HEADER_NAMES.contains(&bare)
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
