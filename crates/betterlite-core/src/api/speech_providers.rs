pub mod config_source;
pub mod elevenlabs;
pub mod live_reads;
pub mod mappers;
mod minimax_config;
pub mod operations;
mod runway_config;
pub mod settings;
pub mod soniox;

use std::error::Error as StdError;
use std::io::{Error as IoError, ErrorKind};
use std::iter::successors;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use h2::Error as StreamError;
use hyper::Error as HyperError;
use url::Url;

fn retry_submission(
    client: &ProxiedClient,
    url: &Url,
    error: &TransportError,
    httpx: bool,
) -> bool {
    if let TransportError::Connect(source) = error {
        // Hyper-util wraps CONNECT reads in a private tunnel error, so stop before its nested socket reset.
        let mut causes = successors(source.source(), |cause| cause.source())
            .take_while(|cause| cause.to_string() != "tunnel error: io error establishing tunnel");
        return source.is_dns()
            || client.policy.route(source.url().unwrap_or(url)).is_none()
            || httpx
                && causes.any(|cause| {
                    cause.to_string() == "tunnel error: unexpected end of file"
                        || cause.downcast_ref::<IoError>().is_some_and(|socket| {
                            matches!(
                                socket.kind(),
                                ErrorKind::ConnectionRefused
                                    | ErrorKind::ConnectionReset
                                    | ErrorKind::UnexpectedEof
                                    // rustls reports handshake alerts as InvalidData during connect.
                                    | ErrorKind::InvalidData
                            )
                        })
                });
    }
    let before_headers = matches!(error, TransportError::Request(_));
    if !(before_headers || httpx && matches!(error, TransportError::Body(_))) {
        return false;
    }
    successors(error.source(), |source| source.source()).any(|source| retry_cause(source, httpx))
}

fn retry_error(failure: TransportError) -> TransportError {
    if let TransportError::Deadline(source) | TransportError::ConnectTimeout(source) = failure {
        TransportError::Request(source)
    } else {
        failure
    }
}

fn retry_cause(source: &(dyn StdError + 'static), httpx: bool) -> bool {
    if !httpx {
        return source
            .downcast_ref::<IoError>()
            .is_some_and(|socket| socket.kind() == ErrorKind::ConnectionReset);
    }
    if let Some(protocol) = source.downcast_ref::<HyperError>() {
        return protocol.is_incomplete_message()
            || protocol.is_parse()
            || protocol
                .source()
                .and_then(|cause| cause.downcast_ref::<IoError>())
                .is_some_and(framing_error);
    }
    source
        .downcast_ref::<StreamError>()
        .is_some_and(StreamError::is_remote)
}

fn framing_error(error: &IoError) -> bool {
    if error.kind() == ErrorKind::UnexpectedEof {
        return true;
    }
    if !matches!(
        error.kind(),
        ErrorKind::InvalidInput | ErrorKind::InvalidData
    ) {
        return false;
    }
    // Hyper's chunk decoder and TLS share IO error kinds. Only replay known HTTP framing errors.
    let message = error.to_string().to_ascii_lowercase();
    message.starts_with("invalid chunk ")
        || message.starts_with("invalid trailer ")
        || message.starts_with("invalid header ")
        || matches!(message.as_str(), "partial header" | "invalid new line")
}

mod tests;
