use std::error::Error;
use std::io;

use betterlite_http::error::HttpError;
use http::header::{InvalidHeaderName, InvalidHeaderValue};
use rmcp::ServiceError;
use rmcp::model::ErrorData;
use tokio::time::error::Elapsed;

use self::Transport::{Http, Io, Sdk};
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
        return transport_kind(Http(http));
    }
    if let Some(http) = error.downcast_ref::<HttpError>() {
        return client_kind(http);
    }
    if let Some(failure) = error.downcast_ref::<McpFailure>() {
        return Some(protocol_kind(failure));
    }
    if let Some(sdk) = error.downcast_ref::<SdkError>() {
        return transport_kind(Sdk(sdk));
    }
    if let Some(service) = error.downcast_ref::<ServiceError>() {
        return service_kind(service);
    }
    if let Some(data) = error.downcast_ref::<ErrorData>() {
        return Some(rpc_kind(data.code.0, &data.message));
    }
    let source = error.downcast_ref::<io::Error>()?;
    transport_kind(Io(source.kind()))
}

#[derive(Clone, Copy)]
enum Transport<'error> {
    Http(&'error McpHttpError),
    Sdk(&'error SdkError),
    Io(io::ErrorKind),
}

#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive table shares diagnostic outcomes across native transport error types"
)]
fn transport_kind(error: Transport<'_>) -> Option<Kind> {
    match error {
        Http(McpHttpError::Connect(_))
        | Io(
            io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable,
        ) => Some(Kind::Unreachable),
        Http(
            McpHttpError::Timeout(_) | McpHttpError::HeadTimeout(_) | McpHttpError::BodyTimeout(_),
        )
        | Io(io::ErrorKind::TimedOut) => Some(Kind::Timeout),
        Http(McpHttpError::Request(_) | McpHttpError::Body(_))
        | Io(
            io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected,
        ) => Some(Kind::Interrupted),
        Http(
            McpHttpError::HeaderName { .. }
            | McpHttpError::HeaderValue { .. }
            | McpHttpError::HeaderText { .. },
        ) => Some(Kind::Header),
        Http(McpHttpError::Status(head)) => Some(Kind::Http(head.status)),
        Http(McpHttpError::Client(source)) => client_kind(source),
        Sdk(SdkError::ContentType { .. }) => Some(Kind::ContentType),
        Sdk(SdkError::Json(_)) => Some(Kind::InvalidResponse),
        Sdk(SdkError::SessionClosed) => Some(Kind::Closed),
        Sdk(SdkError::Http(source)) => transport_kind(Http(source)),
        Sdk(SdkError::Io(source)) => transport_kind(Io(source.kind())),
        Sdk(SdkError::Service(source)) => service_kind(source),
        Sdk(source @ SdkError::JsonRpc(_)) => protocol_failure(source).as_ref().map(protocol_kind),
        Http(
            McpHttpError::Tls(_)
            | McpHttpError::BodyTooLarge { .. }
            | McpHttpError::Credential(_)
            | McpHttpError::SigV4(_)
            | McpHttpError::CredentialMethod(_)
            | McpHttpError::CredentialUrl(_)
            | McpHttpError::RepeatedHeader { .. }
            | McpHttpError::Uri(_),
        )
        | Sdk(
            SdkError::Sse(_)
            | SdkError::EventTooLarge { .. }
            | SdkError::EndpointUrl(_)
            | SdkError::EndpointMissing
            | SdkError::AlreadyOpen
            | SdkError::OriginMismatch { .. }
            | SdkError::Redirect { .. },
        )
        | Io(_) => None,
    }
}

fn client_kind(error: &HttpError) -> Option<Kind> {
    if matches!(error, HttpError::Timeout) {
        return Some(Kind::Timeout);
    }
    let (HttpError::Client(source) | HttpError::Request(source)) = error else {
        return None;
    };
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

fn service_kind(error: &ServiceError) -> Option<Kind> {
    if let ServiceError::TransportSend(send_error) = error {
        return transport_kind(Sdk(send_error.error.downcast_ref::<SdkError>()?));
    }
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
