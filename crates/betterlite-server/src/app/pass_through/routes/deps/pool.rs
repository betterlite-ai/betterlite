use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;

use crate::pass_through_lifecycle::request_prep::prepare::PassThroughClientPool;

// get_async_httpx_client caches a client per timeout, and here every request carries its timeout as its own deadline, so one client serves all of them
pub struct SharedClientPool {
    pub client: ProxiedClient,
}

impl PassThroughClientPool for SharedClientPool {
    fn client(&self, _timeout: Duration) -> Result<ProxiedClient, PoolError> {
        Ok(self.client.clone())
    }
}
