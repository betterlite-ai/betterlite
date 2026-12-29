use std::future::Future;

use betterlite_config::proxy::ProxyRoute;
use betterlite_http::error::HttpError;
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
        // HTTPX builds all proxy transports before choosing a destination.
        for (mount, route) in &self.policy.primary {
            if mount.httpx {
                let failure = match route {
                    ProxyRoute::Forward(_) => continue,
                    ProxyRoute::Invalid { name } => {
                        HttpError::InvalidProxyUrl { name: name.clone() }
                    }
                    ProxyRoute::Unsupported { scheme } => HttpError::UnsupportedProxyScheme {
                        scheme: scheme.clone(),
                    },
                };
                return Err(TransportError::Rejected(failure));
            }
        }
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
