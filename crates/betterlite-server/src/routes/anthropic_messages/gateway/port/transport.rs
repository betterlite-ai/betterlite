use std::convert::Infallible;
use std::error::Error as _;
use std::future::ready;
use std::io::Error as IoError;
use std::iter::successors;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Error as BodyError;
use axum::body::Body;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::stream::BodyStream;
use betterlite_http::proxy::{ProxiedClient, StreamResponse};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use futures_util::{StreamExt as _, TryStreamExt as _};
use http::header::{CONTENT_ENCODING, CONTENT_LENGTH};
use http::{Request, Response, Version};
use tower::{ServiceExt as _, service_fn};
use tower_http::decompression::Decompression;

use super::{NativeRequest, PortError};

pub(super) async fn client(
    request: &NativeRequest,
    streaming: bool,
) -> Result<&ProxiedClient, PortError> {
    let base = &request.host.anthropic.client;
    let Some(services) = &request.streams else {
        return Ok(base);
    };
    let Some(factory) = services.factory.as_ref().filter(|_| streaming) else {
        return Ok(base);
    };
    services
        .encoded
        .get_or_try_init(|| async {
            let build = Arc::clone(factory);
            base.tracker
                .spawn_blocking(move || build())
                .await
                .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?
                .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))
        })
        .await
}

#[derive(Debug, thiserror::Error)]
#[error("could not decode the compressed response")]
pub(super) struct DecodingError(#[source] BodyError);

fn body_error(error: BodyError) -> IoError {
    // Tower preserves errors from the input body separately from errors raised by its decoder.
    if successors(error.source(), |&cause| cause.source()).any(|cause| cause.is::<HttpError>()) {
        IoError::other(error)
    } else {
        IoError::other(DecodingError(error))
    }
}

fn declared(response: &StreamResponse) -> Option<u64> {
    let head = &response.response;
    if head.version() != Version::HTTP_2 {
        return None;
    }
    head.headers()
        .get(CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn count(reads: BodyStream, length: Option<u64>) -> (BodyStream, Option<Arc<AtomicBool>>) {
    let Some(mut remaining) = length else {
        return (reads, None);
    };
    let incomplete = Arc::new(AtomicBool::new(remaining != 0));
    let progress = Arc::clone(&incomplete);
    let counted = reads.inspect_ok(move |bytes| {
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        remaining = remaining.saturating_sub(size);
        progress.store(remaining != 0, Ordering::Relaxed);
    });
    (counted.boxed(), Some(incomplete))
}

pub(super) enum Progress {
    Plain(Option<u64>),
    Decoded(Option<Arc<AtomicBool>>),
}

impl Progress {
    pub(super) fn watch(self, reads: BodyStream) -> (BodyStream, Option<Arc<AtomicBool>>) {
        match self {
            Self::Plain(length) => count(reads, length),
            Self::Decoded(incomplete) => (reads, incomplete),
        }
    }
}

pub(super) async fn decode(response: StreamResponse) -> (StreamResponse, Progress) {
    let length = declared(&response);
    if !response.response.headers().contains_key(CONTENT_ENCODING) {
        return (response, Progress::Plain(length));
    }
    let (head, lease, raw) = response.into_parts();
    let (counted, incomplete) = count(raw, length);
    let encoded = head.map(|()| Body::from_stream(counted));
    // Use the same streaming decoder as reqwest, with the byte counter inside its body.
    let passthrough = service_fn(|request: Request<Response<Body>>| {
        ready(Ok::<_, Infallible>(request.into_body()))
    });
    let Ok(decoded) = Decompression::new(passthrough)
        .no_br()
        .no_zstd()
        .oneshot(Request::new(encoded))
        .await;
    let (parts, body) = decoded.into_parts();
    let reads = Body::new(body)
        .into_data_stream()
        .map_ok(|bytes| bytes.to_vec())
        .map_err(body_error);
    let stream = StreamResponse::from_stream(Response::from_parts(parts, ()), lease, reads);
    (stream, Progress::Decoded(incomplete))
}
