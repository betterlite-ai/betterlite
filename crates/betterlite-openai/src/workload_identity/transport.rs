use std::future::Future;

use betterlite_http::proxy::outbound::OutboundRequest;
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
