use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::{TlsPolicy, Verification, user_agent};
use betterlite_core::api::vector_store_http_write::service::{WriteRequest, WriteTransport};
use betterlite_core::api::video_remix_list_transport::client::{
    VideoClientSource, VideoSyncClient,
};
use betterlite_core::api::video_status_transport::clients::{
    AsyncClient as StatusAsyncClient, ClientFactories, SyncClient as StatusSyncClient, send_pooled,
};
use betterlite_core::api::video_status_transport::records::StatusRequest;
use betterlite_core::api::videos_http_transport::client::{
    ClientError, ClientRequest, ClientSource,
};
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::identity::provider_id::ProviderId;
use pyo3_async_runtimes::tokio::get_runtime;

// the B173 pool behind one session: the default client plus the per-ssl_verify clients it builds
pub(crate) struct NativeSource {
    environment: BTreeMap<String, String>,
    policy: Arc<ProxyPolicy>,
    default: ProxiedClient,
}

impl NativeSource {
    pub(crate) fn new(environment: &BTreeMap<String, String>, default: &ProxiedClient) -> Self {
        Self {
            environment: environment.clone(),
            policy: Arc::clone(&default.policy),
            default: default.clone(),
        }
    }

    fn client_with(&self, ssl_verify: Option<bool>) -> Result<ProxiedClient, PoolError> {
        match ssl_verify {
            Some(false) => {
                let tls = TlsPolicy {
                    verification: Verification::Disabled,
                    ca_file: None,
                    certificate: None,
                    http2: false,
                    ecdh_curve: None,
                    user_agent: user_agent(&self.environment),
                };
                ProxiedClient::outbound_with_tls(&self.policy, &tls).map_err(PoolError::Client)
            }
            Some(true) | None => Ok(self.default.clone()),
        }
    }
}

impl ClientSource for NativeSource {
    type Client = ProxiedClient;

    fn client(&self, request: ClientRequest<'_>) -> Result<Self::Client, ClientError> {
        self.client_with(request.ssl_verify)
            .map_err(ClientError::Pool)
    }
}

// LiteLLM's blocking HTTPHandler over the pooled client: the native sync calls block on this one
pub(crate) struct BlockingClient(pub(crate) ProxiedClient);

impl VideoSyncClient for BlockingClient {
    fn send(&self, request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        get_runtime().block_on(WriteTransport::send(&self.0, request))
    }
}

impl VideoClientSource for NativeSource {
    type SyncClient = BlockingClient;
    type AsyncClient = ProxiedClient;
    type Error = ClientError;

    fn sync_client(&self, ssl_verify: Option<bool>) -> Result<Self::SyncClient, Self::Error> {
        Ok(BlockingClient(
            self.client_with(ssl_verify).map_err(ClientError::Pool)?,
        ))
    }

    fn async_client(
        &self,
        _provider: ProviderId,
        ssl_verify: Option<bool>,
    ) -> Result<Self::AsyncClient, Self::Error> {
        self.client_with(ssl_verify).map_err(ClientError::Pool)
    }
}

// the status transport's two client handles, both over the pooled client
pub(crate) struct StatusClient(pub(crate) ProxiedClient);

impl StatusSyncClient for StatusClient {
    fn send(&self, request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        get_runtime().block_on(send_pooled(&self.0, request))
    }
}

#[async_trait]
impl StatusAsyncClient for StatusClient {
    async fn send(&self, request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        send_pooled(&self.0, request).await
    }
}

pub(crate) struct StatusFactories {
    pub(crate) source: NativeSource,
}

impl ClientFactories for StatusFactories {
    type Synchronous = StatusClient;
    type Asynchronous = StatusClient;

    fn sync_client(&self, ssl_verify: Option<bool>) -> Result<Self::Synchronous, PoolError> {
        Ok(StatusClient(self.source.client_with(ssl_verify)?))
    }

    fn async_client(
        &self,
        _provider: ProviderId,
        ssl_verify: Option<bool>,
    ) -> Result<Self::Asynchronous, PoolError> {
        Ok(StatusClient(self.source.client_with(ssl_verify)?))
    }
}

mod tests;
