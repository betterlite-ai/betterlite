use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_openai::containers::container_file_http::proxied::outbound_request;
use betterlite_openai::containers::container_file_http::request::SslVerify;
use betterlite_openai::containers::container_file_http::transport::{
    BlockingClient, ClientSource, ContainerHttpReply, ContainerHttpRequest, TransferError,
};
use betterlite_sdk::router_container::transport::{AsyncTransport, execute};
use pyo3_async_runtimes::tokio::get_runtime;

mod tests;

// One pooled client per session and the deadline its call asked for; a supplied Python client never crosses
#[derive(Clone)]
pub(crate) struct Source {
    pub(crate) client: ProxiedClient,
    pub(crate) deadline: Duration,
}

pub(crate) struct BlockingTransport {
    client: ProxiedClient,
    deadline: Duration,
}

impl ClientSource for Source {
    type Blocking = BlockingTransport;
    type Asynchronous = AsyncTransport;

    fn blocking_client(
        &self,
        _ssl_verify: Option<&SslVerify>,
    ) -> Result<BlockingTransport, PoolError> {
        Ok(BlockingTransport {
            client: self.client.clone(),
            deadline: self.deadline,
        })
    }

    fn async_client(&self, _ssl_verify: Option<&SslVerify>) -> Result<AsyncTransport, PoolError> {
        Ok(AsyncTransport {
            client: self.client.clone(),
            deadline: self.deadline,
        })
    }
}

impl BlockingClient for BlockingTransport {
    fn send(&self, request: &ContainerHttpRequest) -> Result<ContainerHttpReply, TransferError> {
        let outbound = outbound_request(request, self.deadline)?;
        get_runtime().block_on(execute(&self.client, outbound))
    }
}
