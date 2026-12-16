use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::mem;
use std::pin::Pin;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, StreamResponse};
use betterlite_openai::request::is_credential_header;
use futures_util::stream::BoxStream;
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use crate::vertex_embedding_call::post::{ClientTimeout, PostError};

pub type PostFuture<'request> =
    Pin<Box<dyn Future<Output = Result<PostReply, PostError>> + Send + 'request>>;

pub type OpenFuture<'request> =
    Pin<Box<dyn Future<Output = Result<OpenedReply, PostError>> + Send + 'request>>;

// the body of a streamed response as the pool hands it out
pub type Chunks = BoxStream<'static, Result<Vec<u8>, HttpError>>;

pub struct PostRequest<'request> {
    pub url: &'request str,
    pub headers: &'request BTreeMap<String, SecretString>,
    pub body: &'request [u8],
    pub timeout: ClientTimeout,
}

pub struct PostReply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

pub struct OpenedReply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Chunks,
}

// LiteLLM's httpx handlers: post waits for the whole answer, post(..., stream=True) returns at the head
pub trait GeminiPost: Send + Sync {
    fn post<'request>(&'request self, request: PostRequest<'request>) -> PostFuture<'request>;

    fn open<'request>(&'request self, request: PostRequest<'request>) -> OpenFuture<'request>;
}

pub type CallerHeaders = [(String, SecretString)];

const NO_CALLER_HEADERS: &CallerHeaders = &[];

impl GeminiPost for ProxiedClient {
    fn post<'request>(&'request self, request: PostRequest<'request>) -> PostFuture<'request> {
        Box::pin(buffered(self, request, NO_CALLER_HEADERS))
    }

    fn open<'request>(&'request self, request: PostRequest<'request>) -> OpenFuture<'request> {
        request.open_stream(self, NO_CALLER_HEADERS)
    }
}

impl<'request> PostRequest<'request> {
    #[must_use]
    pub fn open_stream(
        self,
        client: &'request ProxiedClient,
        supplied: &'request CallerHeaders,
    ) -> OpenFuture<'request> {
        Box::pin(async move {
            let stream = send(client, &self, supplied).await?;
            Ok(opened(stream))
        })
    }
}

fn opened(mut stream: StreamResponse) -> OpenedReply {
    OpenedReply {
        status: stream.response.status().as_u16(),
        headers: mem::take(stream.response.headers_mut()),
        body: stream.body_stream(),
    }
}

pub async fn buffered(
    client: &ProxiedClient,
    request: PostRequest<'_>,
    supplied: &CallerHeaders,
) -> Result<PostReply, PostError> {
    let response = send(client, &request, supplied)
        .await?
        .buffered(client.limits.body_bytes)
        .await
        .map_err(send_error)?;
    Ok(PostReply {
        status: response.status,
        headers: response.headers,
        body: response.body,
    })
}

fn outbound_request(
    client: &ProxiedClient,
    request: &PostRequest<'_>,
    supplied: &CallerHeaders,
) -> Result<OutboundRequest, PostError> {
    let url = Url::parse(request.url).map_err(PostError::Url)?;
    let headers = wire_headers(request.headers, supplied)?;
    let deadline = match request.timeout {
        ClientTimeout::Explicit(timeout) => timeout.total,
        ClientTimeout::HandlerDefault => client.limits.read_timeout,
    };
    Ok(OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(request.body.to_vec()),
        deadline,
    })
}

async fn send(
    client: &ProxiedClient,
    request: &PostRequest<'_>,
    supplied: &CallerHeaders,
) -> Result<StreamResponse, PostError> {
    let outbound = outbound_request(client, request, supplied)?;
    client.send_following(outbound).await.map_err(send_error)
}

pub fn wire_headers(
    headers: &BTreeMap<String, SecretString>,
    supplied: &CallerHeaders,
) -> Result<HeaderMap, PostError> {
    let mut map = HeaderMap::new();
    let names: HashSet<&str> = supplied
        .iter()
        .map(|(name, _value)| name.as_str())
        .collect();
    let mut ordered: IndexMap<&str, &SecretString> = headers
        .iter()
        .filter(|(name, _value)| !names.contains(name.as_str()))
        .map(|(name, value)| (name.as_str(), value))
        .collect();
    ordered.extend(supplied.iter().map(|(name, value)| (name.as_str(), value)));
    for (name, secret) in ordered {
        let header =
            HeaderName::from_bytes(name.as_bytes()).map_err(|source| PostError::HeaderName {
                name: name.to_owned(),
                source,
            })?;
        let mut value = HeaderValue::from_str(secret.expose_secret()).map_err(|source| {
            PostError::HeaderValue {
                name: name.to_owned(),
                source,
            }
        })?;
        value.set_sensitive(is_credential_header(header.as_str()));
        map.try_append(header, value)
            .map_err(|_error| PostError::Send {
                source: TransportError::HeadersTooLarge {
                    limit: map.capacity(),
                },
            })?;
    }
    Ok(map)
}

fn send_error(source: TransportError) -> PostError {
    match source {
        TransportError::ConnectTimeout(_) | TransportError::Deadline(_) => PostError::Timeout,
        other @ (TransportError::Rejected(_)
        | TransportError::Build(_)
        | TransportError::Connect(_)
        | TransportError::Request(_)
        | TransportError::Body(_)
        | TransportError::HeadersTooLarge { .. }
        | TransportError::BodyTooLarge { .. }
        | TransportError::InvalidHeader { .. }
        | TransportError::MultipartContentType { .. }
        | TransportError::MultipartBoundaryHeader { .. }
        | TransportError::MultipartBoundary { .. }
        | TransportError::Mock(_)
        | TransportError::Closed
        | TransportError::DrainTimeout { .. }
        | TransportError::TooManyRedirects { .. }
        | TransportError::RedirectTarget { .. }
        | TransportError::RedirectUrl { .. }
        | TransportError::RedirectUserinfo
        | TransportError::RedirectScheme { .. }
        | TransportError::InsecureRedirect
        | TransportError::RedirectBody) => PostError::Send { source: other },
    }
}
