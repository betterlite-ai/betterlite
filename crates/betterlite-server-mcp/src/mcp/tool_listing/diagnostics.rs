use super::error::Failure;
use crate::mcp::upstream_auth::failures::upstream_failure_suffix;
use crate::mcp::upstream_client::ClientError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_redact::secret::Redactor;

pub(super) fn log_failure(error: &Failure, name: &str, redactor: &Redactor) {
    let (kind, upstream): (&str, Option<&SdkError>) = match error {
        Failure::Session(SessionError::Runtime(source)) => {
            ("upstream session", Some(source.as_ref()))
        }
        Failure::Session(SessionError::Stream(source)) => {
            ("upstream stream", Some(source.source_error().as_ref()))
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
    let suffix = upstream.map_or_else(String::new, |source| {
        upstream_failure_suffix(source, redactor)
    });
    tracing::warn!("Failed to get tools from server {name}: {kind}{suffix}");
}
