use std::mem;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt as _, TryStream};
use reqwest::Client;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::error::HttpError;
use crate::proxy::limits::read_bounded;
use crate::proxy::transport_error::TransportError;
use crate::proxy::{StreamResponse, UpstreamResponse};

// Keeps the pooled client and the drain count alive for as long as the body can still be read.
pub struct Lease {
    pub(crate) _client: Client,
    pub(crate) _token: TaskTrackerToken,
}

struct LeasedStream {
    inner: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    _lease: Lease,
}

impl Stream for LeasedStream {
    type Item = Result<Vec<u8>, HttpError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_next_unpin(cx)
    }
}

impl StreamResponse {
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        http::Response<()>,
        Lease,
        BoxStream<'static, Result<Vec<u8>, HttpError>>,
    ) {
        let Self { response, lease } = self;
        let mut head = http::Response::new(());
        *head.status_mut() = response.status();
        head.headers_mut().clone_from(response.headers());
        let body = response
            .bytes_stream()
            .map(|chunk| {
                chunk
                    .map(|bytes| bytes.to_vec())
                    .map_err(HttpError::Request)
            })
            .boxed();
        (head, lease, body)
    }

    #[must_use]
    pub fn from_stream<S>(head: http::Response<()>, lease: Lease, stream: S) -> Self
    where
        S: TryStream<Ok = Vec<u8>, Error = std::io::Error> + Send + 'static,
    {
        Self {
            response: reqwest::Response::from(head.map(reqwest::Body::wrap_stream(stream))),
            lease,
        }
    }

    pub async fn buffered(mut self, limit: usize) -> Result<UpstreamResponse, TransportError> {
        let status = self.response.status().as_u16();
        let headers = mem::take(self.response.headers_mut());
        let body = read_bounded(&mut self.response, limit)
            .await
            .map_err(TransportError::reading)?;
        Ok(UpstreamResponse {
            status,
            headers,
            body,
        })
    }

    #[must_use]
    pub fn body_stream(self) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
        let inner = self
            .response
            .bytes_stream()
            .map(|chunk| {
                chunk
                    .map(|bytes| bytes.to_vec())
                    .map_err(HttpError::Request)
            })
            .boxed();
        LeasedStream {
            inner,
            _lease: self.lease,
        }
        .boxed()
    }
}

// the transformed-response pair used by the search bridge travels through these two calls
#[cfg(test)]
mod parts {
    use crate::proxy::StreamResponse;
    use crate::proxy::outbound::{OutboundRequest, RequestBody};
    use crate::proxy::tests::{default_client, reply, serve};
    use futures_util::StreamExt as _;
    use futures_util::stream::iter;
    use http::{HeaderMap, HeaderValue, Response, StatusCode};
    use reqwest::Method;
    use std::time::Duration;

    #[tokio::test]
    async fn into_parts_keeps_the_status_headers_body_and_lease() {
        let server = serve(
            reply(&["201 Created", "x-marker: kept"], b"abc"),
            Duration::ZERO,
        )
        .await;
        let client = default_client();
        let request = OutboundRequest {
            method: Method::GET,
            url: server.base.clone(),
            query: Vec::new(),
            headers: HeaderMap::new(),
            body: RequestBody::Empty,
            deadline: Duration::from_secs(5),
        };
        let (head, lease, body) = client.send(request).await.unwrap().into_parts();
        assert_eq!(head.status(), StatusCode::CREATED);
        assert_eq!(head.headers().get("x-marker").unwrap(), "kept");
        let chunks: Vec<Vec<u8>> = body.map(|chunk| chunk.unwrap()).collect().await;
        assert_eq!(chunks, vec![b"abc".to_vec()]);
        drop(lease);
    }

    #[tokio::test]
    async fn from_stream_serves_the_supplied_head_and_bytes() {
        let server = serve(reply(&["200 OK", "content-length: 0"], b""), Duration::ZERO).await;
        let client = default_client();
        let request = OutboundRequest {
            method: Method::GET,
            url: server.base.clone(),
            query: Vec::new(),
            headers: HeaderMap::new(),
            body: RequestBody::Empty,
            deadline: Duration::from_secs(5),
        };
        let (origin, lease, drained) = client.send(request).await.unwrap().into_parts();
        assert_eq!(origin.status(), StatusCode::OK);
        drop(drained);
        let mut head = Response::new(());
        *head.status_mut() = StatusCode::ACCEPTED;
        head.headers_mut()
            .insert("x-made", HeaderValue::from_static("yes"));
        let body = iter(vec![
            Ok::<Vec<u8>, std::io::Error>(b"ab".to_vec()),
            Ok(b"c".to_vec()),
        ]);
        let response = StreamResponse::from_stream(head, lease, body);
        let buffered = response.buffered(16).await.unwrap();
        assert_eq!(buffered.status, 202_u16);
        assert_eq!(buffered.headers.get("x-made").unwrap(), "yes");
        assert_eq!(buffered.body, b"abc");
    }
}

mod tests;
