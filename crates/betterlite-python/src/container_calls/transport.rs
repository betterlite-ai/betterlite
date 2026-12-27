use std::future::{Future, ready};
use std::time::Duration;

use betterlite_core::api::container_collection_http::{
    CollectionReply, CollectionRequest, CollectionTransport,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_openai::containers::container_file_http::proxied::outbound_request;
use betterlite_openai::containers::container_file_http::request::SslVerify;
use betterlite_openai::containers::container_file_http::transport::{
    BlockingClient, ClientSource, ContainerHttpReply, ContainerHttpRequest, TransferError,
};
use betterlite_sdk::router_container::transport::{AsyncTransport, collection_outbound, execute};
use pyo3_async_runtimes::tokio::get_runtime;

mod tests;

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

impl CollectionTransport for BlockingTransport {
    fn send(&self, request: &CollectionRequest) -> impl Future<Output = CollectionReply> + Send {
        let deadline = request.timeout.unwrap_or(self.deadline);
        let reply = match collection_outbound(request, deadline) {
            Ok(outbound) => get_runtime().block_on(execute(&self.client, outbound)),
            Err(error) => Err(error),
        };
        ready(reply)
    }
}
