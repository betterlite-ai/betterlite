use std::time::Duration;

use betterlite_core::api::container_collection_http::{
    CollectionReply, CollectionRequest, CollectionTransport,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_openai::containers::container_file_http::request::SslVerify;
use betterlite_openai::containers::container_file_http::transport::{
    BlockingClient, ClientSource, ContainerHttpReply, ContainerHttpRequest, TransferError,
};
use betterlite_sdk::router_container::transport::AsyncTransport;

pub(super) struct Pool {
    pub(super) client: ProxiedClient,
    pub(super) deadline: Duration,
}

// The SDK shares a client source between its sync and async methods. A server never supplies a blocking client.
pub(super) enum NoBlocking {}

impl BlockingClient for NoBlocking {
    fn send(&self, _request: &ContainerHttpRequest) -> Result<ContainerHttpReply, TransferError> {
        match *self {}
    }
}

impl CollectionTransport for NoBlocking {
    async fn send(&self, _request: &CollectionRequest) -> CollectionReply {
        match *self {}
    }
}

impl ClientSource for Pool {
    type Blocking = NoBlocking;
    type Asynchronous = AsyncTransport;

    fn blocking_client(&self, _verify: Option<&SslVerify>) -> Result<NoBlocking, PoolError> {
        Err(PoolError::Closed)
    }

    fn async_client(&self, _verify: Option<&SslVerify>) -> Result<AsyncTransport, PoolError> {
        Ok(AsyncTransport {
            client: self.client.clone(),
            deadline: self.deadline,
        })
    }
}
