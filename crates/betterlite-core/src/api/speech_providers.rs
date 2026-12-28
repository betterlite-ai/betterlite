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
        // A rejected CONNECT has no socket refusal in its error chain.
        return source.is_dns()
            || client.policy.route(source.url().unwrap_or(url)).is_none()
            || httpx
                && successors(source.source(), |cause| cause.source()).any(|cause| {
                    cause
                        .downcast_ref::<IoError>()
                        .is_some_and(|socket| socket.kind() == ErrorKind::ConnectionRefused)
                });
    }
    let before_headers = matches!(error, TransportError::Request(_));
    if !(before_headers || httpx && matches!(error, TransportError::Body(_))) {
        return false;
    }
    let mut cause = error.source();
    while let Some(source) = cause {
        if retry_cause(source, httpx) {
            return true;
        }
        cause = source.source();
    }
    false
}

fn retry_error(failure: TransportError) -> TransportError {
    if let TransportError::Deadline(source) | TransportError::ConnectTimeout(source) = failure {
        TransportError::Request(source)
    } else {
        failure
    }
}

fn retry_cause(source: &(dyn StdError + 'static), httpx: bool) -> bool {
    if let Some(socket) = source.downcast_ref::<IoError>() {
        return if httpx {
            matches!(
                socket.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::InvalidInput | ErrorKind::InvalidData
            )
        } else {
            socket.kind() == ErrorKind::ConnectionReset
        };
    }
    if !httpx {
        return false;
    }
    if let Some(protocol) = source.downcast_ref::<HyperError>() {
        return protocol.is_incomplete_message() || protocol.is_parse();
    }
    source
        .downcast_ref::<StreamError>()
        .is_some_and(StreamError::is_remote)
}

mod tests;
