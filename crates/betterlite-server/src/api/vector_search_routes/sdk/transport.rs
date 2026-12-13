use std::sync::Arc;
use std::time::Duration;

use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::vector_store_http_write::service::{WriteRequest, WriteTransport};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_provider::studio_dispatch::file_search::Transport;
use tokio::sync::{OnceCell, Semaphore};
use tokio::time::{Instant, timeout};

use super::{InvokeError, Pending};

pub(in crate::api::vector_search_routes) struct Clients {
    verified: OnceCell<ProxiedClient>,
    unverified: OnceCell<ProxiedClient>,
    pub(in crate::api::vector_search_routes) slots: Arc<Semaphore>,
}

impl Default for Clients {
    fn default() -> Self {
        Self {
            verified: OnceCell::new(),
            unverified: OnceCell::new(),
            slots: Arc::new(Semaphore::new(2)),
        }
    }
}

#[rustfmt::skip]
impl Pending<'_> {
    pub(in crate::api::vector_search_routes) async fn select(&self, limit: Duration) -> Result<ProxiedClient, InvokeError> {
        let Some(verify) = self.verify else {
            return Ok(self.server.shared.client.clone());
        };
        let cell = if verify { &self.pool.verified } else { &self.pool.unverified };
        let client = timeout(limit, cell.get_or_try_init(|| self.initialize(verify))).await??;
        Ok(client.clone())
    }

    async fn initialize(&self, verify: bool) -> Result<ProxiedClient, InvokeError> {
        let server = self.server;
        let base = &server.shared.client;
        let tls = TlsPolicy::resolve(&server.config, &server.shared.environment, Some(verify))?;
        let policy = Arc::clone(&base.policy);
        let limits = base.limits;
        // A cancelled waiter cannot cancel a running certificate read. The job owns its slot.
        let permit = Arc::clone(&self.pool.slots).acquire_owned().await?;
        let mut client = base.tracker.spawn_blocking(move || {
            let builder = apply_policy(base_builder(), &tls)?;
            let built = ProxiedClient::build(builder, &policy, limits).map_err(TlsError::Http);
            drop(permit);
            built
        }).await??;
        client.tracker = base.tracker.clone();
        client.network_mock = base.network_mock;
        Ok(client)
    }
}

impl WriteTransport for Pending<'_> {
    fn default_timeout(&self) -> Duration {
        self.server.shared.client.default_timeout()
    }

    async fn send(&self, mut request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        let start = Instant::now();
        let limit = request.timeout.unwrap_or_else(|| self.default_timeout());
        let client = self.select(limit).await.map_err(|error| {
            // The SDK accepts only wire errors here. Preserve setup failures for the route boundary.
            drop(self.failure.set(error));
            TransportError::Closed
        })?;
        request.timeout = Some(limit.saturating_sub(start.elapsed()));
        let transport = Transport {
            client,
            studio_create: self.studio_create.map(<[u8]>::to_vec),
        };
        transport.send(request).await
    }
}
