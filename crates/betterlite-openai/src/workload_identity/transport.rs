use std::future::Future;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use http::HeaderValue;
use http::header::AUTHORIZATION;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::WorkloadIdentityError;

pub trait WorkloadIdentityTransport: Send + Sync {
    fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send;
}

impl WorkloadIdentityTransport for ProxiedClient {
    async fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        Self::send_buffered(self, request).await
    }
}

pub(super) async fn send_authorized<P: WorkloadIdentityTransport>(
    provider: &P,
    mut request: OutboundRequest,
    token: &SecretString,
) -> Result<UpstreamResponse, WorkloadIdentityError> {
    let mut bearer =
        HeaderValue::try_from(format!("Bearer {}", token.expose_secret())).map_err(|source| {
            WorkloadIdentityError::Transport(TransportError::InvalidHeader {
                name: AUTHORIZATION.to_string(),
                source,
            })
        })?;
    bearer.set_sensitive(true);
    request.headers.insert(AUTHORIZATION, bearer);
    provider
        .send_buffered(request)
        .await
        .map_err(WorkloadIdentityError::Transport)
}

pub(super) fn replay_copy(request: &OutboundRequest) -> OutboundRequest {
    let body = match &request.body {
        RequestBody::Empty => RequestBody::Empty,
        RequestBody::Json(data) => RequestBody::Json(data.clone()),
        RequestBody::Bytes { content_type, data } => RequestBody::Bytes {
            content_type: content_type.clone(),
            data: data.clone(),
        },
        RequestBody::Multipart { boundary, parts } => RequestBody::Multipart {
            boundary: boundary.clone(),
            parts: parts.clone(),
        },
    };
    OutboundRequest {
        method: request.method.clone(),
        url: request.url.clone(),
        query: request.query.clone(),
        headers: request.headers.clone(),
        body,
        deadline: request.deadline,
    }
}
