use std::fmt::{self, Formatter};
use std::future::Future;
use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_headers, text_request};
use betterlite_http::proxy::transport_error::TransportError;
use http::Method;
use thiserror::Error;

#[derive(Clone, PartialEq, Eq)]
pub struct ImageRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

// the signed headers carry the provider credential, so Debug names them without their values
impl fmt::Debug for ImageRequest {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("ImageRequest")
            .field("url", &self.url)
            .field("header_names", &names)
            .field("body_length", &self.body.len())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum TransferError {
    #[error("the provider request timed out")]
    Timeout,
    #[error(transparent)]
    Failed(#[from] TransportError),
}

pub trait ImageTransport: Send + Sync {
    fn post(
        &self,
        request: ImageRequest,
    ) -> impl Future<Output = Result<ImageReply, TransferError>> + Send;
}

// B173 owns client construction; this seam receives the sync client or the async client built with the call timeout
pub trait ClientFactory {
    type Client: ImageTransport;

    fn sync_client(&self) -> Self::Client;

    fn async_client(&self, timeout: Option<Duration>) -> Self::Client;
}

// the pooled client's wire adapter: the signed JSON body, sent with the redirects LiteLLM's httpx handler follows
impl ImageTransport for ProxiedClient {
    async fn post(&self, request: ImageRequest) -> Result<ImageReply, TransferError> {
        let (url, headers) =
            text_request(&self.client, &Method::POST, &request.url, &request.headers)?;
        let reply = self
            .send_following(OutboundRequest {
                method: Method::POST,
                url,
                query: Vec::new(),
                headers,
                body: RequestBody::Json(request.body),
                deadline: self.limits.read_timeout,
            })
            .await
            .map_err(transferred)?
            .buffered(self.limits.body_bytes)
            .await
            .map_err(transferred)?;
        Ok(ImageReply {
            status: reply.status,
            headers: text_headers(&reply.headers),
            body: reply.body,
        })
    }
}

// httpx's timeout is the leaf's own Timeout, which it answers as LiteLLM's 408; every other failure passes through
fn transferred(error: TransportError) -> TransferError {
    if matches!(
        error,
        TransportError::ConnectTimeout(_) | TransportError::Deadline(_)
    ) {
        return TransferError::Timeout;
    }
    TransferError::Failed(error)
}

// the pooled client stands in for both of LiteLLM's handlers; the async one takes the call's timeout as its deadline
impl ClientFactory for ProxiedClient {
    type Client = Self;

    fn sync_client(&self) -> Self {
        self.clone()
    }

    fn async_client(&self, timeout: Option<Duration>) -> Self {
        let mut client = self.clone();
        if let Some(deadline) = timeout {
            client.limits.read_timeout = deadline;
        }
        client
    }
}
