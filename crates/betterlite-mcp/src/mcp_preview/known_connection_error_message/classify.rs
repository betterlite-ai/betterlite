use std::error::Error;
use std::io;

use betterlite_http::error::HttpError;
use http::header::{InvalidHeaderName, InvalidHeaderValue};
use rmcp::ServiceError;
use rmcp::model::ErrorData;
use tokio::time::error::Elapsed;

use super::Kind;
use crate::client::cleanup::failure::{ErrorContext, ReadTimeout, SDK_READ_TIMEOUT_CODE};
use crate::client::http_transport::error::McpHttpError;
use crate::client::sdk_runtime::convert::protocol_failure;
use crate::client::sdk_transport::error::SdkError;
use crate::client::sessions::error::{McpFailure, SessionError};
use crate::credential_contracts::errors::CredError;

pub(super) fn classify(error: &(dyn Error + 'static)) -> Option<Kind> {
    if matches!(
        error.downcast_ref::<CredError>(),
        Some(CredError::UrlCredentialsNotAllowed)
    ) {
        return Some(Kind::UrlCredentials);
    }
    if error.is::<Elapsed>()
        || error.is::<ReadTimeout>()
        || matches!(
            error.downcast_ref::<SessionError<SdkError>>(),
            Some(SessionError::ReadTimeout(_))
        )
    {
        return Some(Kind::Deadline);
    }
    if error.is::<InvalidHeaderName>() || error.is::<InvalidHeaderValue>() {
        return Some(Kind::Header);
    }
    if let Some(http) = error.downcast_ref::<McpHttpError>() {
        return http_kind(http);
    }
    if let Some(http) = error.downcast_ref::<HttpError>() {
        return client_kind(http);
    }
    if let Some(failure) = error.downcast_ref::<McpFailure>() {
        return Some(protocol_kind(failure));
    }
    if let Some(sdk) = error.downcast_ref::<SdkError>() {
        return sdk_kind(sdk);
    }
    if let Some(service) = error.downcast_ref::<ServiceError>() {
        return service_kind(service);
    }
    if let Some(data) = error.downcast_ref::<ErrorData>() {
        return Some(rpc_kind(data.code.0, &data.message));
    }
    error.downcast_ref::<io::Error>().and_then(io_kind)
}

fn http_kind(error: &McpHttpError) -> Option<Kind> {
    match error {
        McpHttpError::Connect(_) => Some(Kind::Unreachable),
        McpHttpError::Timeout(_) | McpHttpError::HeadTimeout(_) | McpHttpError::BodyTimeout(_) => {
            Some(Kind::Timeout)
        }
        McpHttpError::Request(_) | McpHttpError::Body(_) => Some(Kind::Interrupted),
        McpHttpError::HeaderName { .. }
        | McpHttpError::HeaderValue { .. }
        | McpHttpError::HeaderText { .. } => Some(Kind::Header),
        McpHttpError::Status(head) => Some(Kind::Http(head.status)),
        McpHttpError::Client(source) => client_kind(source),
        McpHttpError::Tls(_)
        | McpHttpError::BodyTooLarge { .. }
        | McpHttpError::Credential(_)
        | McpHttpError::SigV4(_)
        | McpHttpError::CredentialMethod(_)
        | McpHttpError::CredentialUrl(_)
        | McpHttpError::RepeatedHeader { .. }
        | McpHttpError::Uri(_) => None,
    }
}

fn client_kind(error: &HttpError) -> Option<Kind> {
    match error {
        HttpError::Timeout => Some(Kind::Timeout),
        HttpError::Client(source) | HttpError::Request(source) => {
            if source.is_connect() {
                Some(Kind::Unreachable)
            } else if source.is_timeout() {
                Some(Kind::Timeout)
            } else if let Some(status) = source.status() {
                Some(Kind::Http(status.as_u16()))
            } else if source.is_body() || source.is_request() {
                Some(Kind::Interrupted)
            } else {
                None
            }
        }
        HttpError::Required { .. }
        | HttpError::DotSegment { .. }
        | HttpError::UnsupportedProxyScheme { .. }
        | HttpError::InvalidProxyUrl { .. }
        | HttpError::TooLarge { .. } => None,
    }
}

fn sdk_kind(error: &SdkError) -> Option<Kind> {
    match error {
        SdkError::ContentType { .. } => Some(Kind::ContentType),
        SdkError::Json(_) => Some(Kind::InvalidResponse),
        SdkError::SessionClosed => Some(Kind::Closed),
        SdkError::Http(source) => http_kind(source),
        SdkError::Io(source) => io_kind(source),
        SdkError::Service(source) => service_kind(source),
        SdkError::JsonRpc(_) => protocol_failure(error).as_ref().map(protocol_kind),
        SdkError::Sse(_)
        | SdkError::EventTooLarge { .. }
        | SdkError::EndpointUrl(_)
        | SdkError::EndpointMissing
        | SdkError::AlreadyOpen
        | SdkError::OriginMismatch { .. }
        | SdkError::Redirect { .. } => None,
    }
}

fn service_kind(error: &ServiceError) -> Option<Kind> {
    if let ServiceError::McpError(data) = error {
        return Some(rpc_kind(data.code.0, &data.message));
    }
    if matches!(error, ServiceError::Timeout { .. }) {
        return Some(Kind::Deadline);
    }
    if matches!(error, ServiceError::TransportClosed) {
        return Some(Kind::Closed);
    }
    if matches!(error, ServiceError::UnexpectedResponse) {
        return Some(Kind::InvalidResponse);
    }
    None
}

fn protocol_kind(error: &McpFailure) -> Kind {
    if error.code == SDK_READ_TIMEOUT_CODE && error.context == Some(ErrorContext::Timeout) {
        Kind::Deadline
    } else {
        rpc_kind(error.code, &error.message)
    }
}

fn rpc_kind(code: i32, message: &str) -> Kind {
    if message.starts_with("Unexpected content type:") {
        Kind::ContentType
    } else if code == -32700 || message.starts_with("Failed to parse") {
        Kind::InvalidRpc(code)
    } else if code == -32000 && message == "Connection closed" {
        Kind::Closed
    } else if code == 32600 && message == "Session terminated" {
        Kind::Terminated
    } else {
        Kind::Rpc(code)
    }
}

fn io_kind(error: &io::Error) -> Option<Kind> {
    match error.kind() {
        io::ErrorKind::ConnectionRefused
        | io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable => Some(Kind::Unreachable),
        io::ErrorKind::TimedOut => Some(Kind::Timeout),
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::NotConnected => Some(Kind::Interrupted),
        _ => None,
    }
}
