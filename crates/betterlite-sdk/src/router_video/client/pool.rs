use async_trait::async_trait;
use betterlite_config::tls::Verification;
use betterlite_core::api::vector_store_http_write::service::WriteRequest;
use betterlite_core::api::video_edit_transport::error::VideoClientError;
use betterlite_core::api::video_edit_transport::seams::VideoClientSource as EditSource;
use betterlite_core::api::video_remix_list_transport::client::{
    VideoClientSource, VideoSyncClient,
};
use betterlite_core::api::video_status_transport::clients::{
    AsyncClient, ClientFactories, SyncClient, send_pooled,
};
use betterlite_core::api::video_status_transport::records::StatusRequest;
use betterlite_core::api::videos_http_transport::client::{
    ClientError, ClientRequest, ClientSource,
};
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::identity::provider_id::ProviderId;

use super::VideoClient;

impl VideoClient {
    fn pooled(&self, verify: Option<bool>) -> Result<ProxiedClient, PoolError> {
        if verify == Some(false) {
            let mut tls = self.tls.clone();
            tls.verification = Verification::Disabled;
            return ProxiedClient::outbound_with_tls(&self.client.policy, &tls)
                .map_err(PoolError::Client);
        }
        Ok(self.client.clone())
    }
}

impl ClientSource for VideoClient {
    type Client = ProxiedClient;
    fn client(&self, request: ClientRequest<'_>) -> Result<Self::Client, ClientError> {
        self.pooled(request.ssl_verify).map_err(ClientError::Pool)
    }
}

impl EditSource for VideoClient {
    type Client = ProxiedClient;
    fn sync_client(&self, verify: Option<bool>) -> Result<Self::Client, VideoClientError> {
        self.pooled(verify).map_err(VideoClientError::Pool)
    }

    fn async_client(
        &self,
        _provider: &str,
        verify: Option<bool>,
    ) -> Result<Self::Client, VideoClientError> {
        self.pooled(verify).map_err(VideoClientError::Pool)
    }
}

impl VideoClientSource for &VideoClient {
    type AsyncClient = ProxiedClient;
    type SyncClient = NoBlocking;
    type Error = PoolError;
    fn sync_client(&self, _verify: Option<bool>) -> Result<NoBlocking, PoolError> {
        Ok(NoBlocking)
    }
    fn async_client(
        &self,
        _provider: ProviderId,
        verify: Option<bool>,
    ) -> Result<ProxiedClient, PoolError> {
        self.pooled(verify)
    }
}

impl ClientFactories for VideoClient {
    type Asynchronous = StatusClient;
    type Synchronous = NoBlocking;
    fn sync_client(&self, _verify: Option<bool>) -> Result<NoBlocking, PoolError> {
        Ok(NoBlocking)
    }
    fn async_client(
        &self,
        _provider: ProviderId,
        verify: Option<bool>,
    ) -> Result<StatusClient, PoolError> {
        self.pooled(verify).map(StatusClient)
    }
}

pub struct StatusClient(ProxiedClient);

#[async_trait]
impl AsyncClient for StatusClient {
    async fn send(&self, request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        send_pooled(&self.0, request).await
    }
}

// Both core transports require a synchronous associated type. No router entry starts a blocking request.
pub struct NoBlocking;

impl SyncClient for NoBlocking {
    fn send(&self, _request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        Err(TransportError::Closed)
    }
}

impl VideoSyncClient for NoBlocking {
    fn send(&self, _request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        Err(TransportError::Closed)
    }
}
