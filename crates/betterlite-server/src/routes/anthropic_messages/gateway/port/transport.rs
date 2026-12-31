use std::convert::Infallible;
use std::future::ready;
use std::io::Error as IoError;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use betterlite_config::tls::TlsPolicy;
use betterlite_http::proxy::stream::BodyStream;
use betterlite_http::proxy::{ProxiedClient, StreamResponse, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use futures_util::{StreamExt as _, TryStreamExt as _};
use http::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH};
use http::{HeaderMap, HeaderValue, Request, Response, Version};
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
    if !streaming || !services.tls.http2 || base.network_mock {
        return Ok(base);
    }
    services
        .encoded
        .get_or_try_init(|| async {
            let tls = services.tls.clone();
            let pooled = base.clone();
            base.tracker
                .spawn_blocking(move || encoded_client(pooled, &tls))
                .await
                .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?
                .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))
        })
        .await
}

// Reqwest's automatic decoder would erase the encoded Content-Length before the gateway sees it.
fn encoded_client(mut pooled: ProxiedClient, tls: &TlsPolicy) -> Result<ProxiedClient, TlsError> {
    let encodings = HeaderValue::from_static("gzip,deflate");
    let builder = apply_policy(base_builder(), tls)?
        .no_gzip()
        .no_deflate()
        .default_headers(HeaderMap::from_iter([(ACCEPT_ENCODING, encodings)]));
    pooled.client = ProxiedClient::build(builder, &pooled.policy, pooled.limits)?.client;
    Ok(pooled)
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
        .map_err(IoError::other);
    let stream = StreamResponse::from_stream(Response::from_parts(parts, ()), lease, reads);
    (stream, Progress::Decoded(incomplete))
}
