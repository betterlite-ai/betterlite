use std::future::Future;

use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, base_builder};

pub trait WorkloadIdentityTransport: Send + Sync {
    fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send;

    fn send_exchange(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        self.send_buffered(request)
    }
}

impl WorkloadIdentityTransport for ProxiedClient {
    async fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        Self::send_buffered(self, request).await
    }

    async fn send_exchange(
        &self,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        let client = self.exchange_client(base_builder(), &request.url)?;
        client.send_buffered(request).await
    }
}
