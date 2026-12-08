use super::error::Failure;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::faults::list_outcomes::{ListFailure, ListFailureKind, UpstreamResponseView};
use std::io::ErrorKind;

pub(super) fn classify(failure: &Failure) -> ListFailure {
    let kind = match failure {
        Failure::Timeout(_) | Failure::Session(SessionError::ReadTimeout(_)) => {
            ListFailureKind::Timeout
        }
        Failure::Connection(_) => ListFailureKind::Connection,
        Failure::Session(SessionError::Runtime(source)) => return sdk_failure(source),
        Failure::Session(SessionError::Stream(source)) => {
            return sdk_failure(source.source_error());
        }
        Failure::Session(_)
        | Failure::Client(_)
        | Failure::Environment(_)
        | Failure::Auth(_)
        | Failure::Sign(_)
        | Failure::Json(_)
        | Failure::Tool(_)
        | Failure::UpstreamAuth(_)
        | Failure::ServerList(_)
        | Failure::Http(_) => ListFailureKind::Other,
    };
    ListFailure {
        kind,
        responses: Vec::new(),
    }
}

fn sdk_failure(error: &SdkError) -> ListFailure {
    let mut failure = ListFailure {
        kind: ListFailureKind::Other,
        responses: Vec::new(),
    };
    match error {
        SdkError::Http(http) => record_http(http, &mut failure),
        SdkError::Io(source)
            if matches!(
                source.kind(),
                ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionReset
                    | ErrorKind::BrokenPipe
            ) =>
        {
            failure.kind = ListFailureKind::Connection;
        }
        SdkError::Io(_)
        | SdkError::Sse(_)
        | SdkError::EventTooLarge { .. }
        | SdkError::ContentType { .. }
        | SdkError::Json(_)
        | SdkError::EndpointUrl(_)
        | SdkError::EndpointMissing
        | SdkError::AlreadyOpen
        | SdkError::SessionClosed
        | SdkError::OriginMismatch { .. }
        | SdkError::Redirect { .. }
        | SdkError::Service(_)
        | SdkError::JsonRpc(_) => {}
    }
    failure
}

fn record_http(error: &McpHttpError, failure: &mut ListFailure) {
    match error {
        McpHttpError::Status(head) => failure.responses.push(UpstreamResponseView {
            status: head.status,
            www_authenticate: head
                .headers
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        }),
        McpHttpError::Timeout(_) | McpHttpError::HeadTimeout(_) | McpHttpError::BodyTimeout(_) => {
            failure.kind = ListFailureKind::HttpTimeout;
        }
        McpHttpError::Connect(_)
        | McpHttpError::Request(_)
        | McpHttpError::Body(_)
        | McpHttpError::Client(_) => failure.kind = ListFailureKind::HttpTransport,
        McpHttpError::Tls(_)
        | McpHttpError::BodyTooLarge { .. }
        | McpHttpError::Credential(_)
        | McpHttpError::SigV4(_)
        | McpHttpError::CredentialMethod(_)
        | McpHttpError::CredentialUrl(_)
        | McpHttpError::HeaderName { .. }
        | McpHttpError::HeaderValue { .. }
        | McpHttpError::HeaderText { .. }
        | McpHttpError::RepeatedHeader { .. }
        | McpHttpError::Uri(_) => {}
    }
}
