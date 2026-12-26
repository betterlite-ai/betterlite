use std::time::Duration;

use betterlite_core::api::container_collection_http::{
    CollectionReply, CollectionRequest, CollectionTransport,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::containers::container_file_http::proxied::{
    outbound_request, reply_headers,
};
use betterlite_openai::containers::container_file_http::transport::{
    AsyncClient, ContainerHttpReply, ContainerHttpRequest, TransferError,
};

// The awaited container transport: one pooled client and the deadline its call asked for
pub struct AsyncTransport {
    pub client: ProxiedClient,
    pub deadline: Duration,
}

impl AsyncClient for AsyncTransport {
    async fn send(
        &self,
        request: &ContainerHttpRequest,
    ) -> Result<ContainerHttpReply, TransferError> {
        let outbound = outbound_request(request, self.deadline)?;
        execute(&self.client, outbound).await
    }
}

impl CollectionTransport for AsyncTransport {
    async fn send(&self, request: &CollectionRequest) -> CollectionReply {
        let deadline = request.timeout.unwrap_or(self.deadline);
        let outbound = collection_outbound(request, deadline)?;
        execute(&self.client, outbound).await
    }
}

// the collection request as the file transport's outbound shape, with the JSON body it carries
pub fn collection_outbound(
    request: &CollectionRequest,
    deadline: Duration,
) -> Result<OutboundRequest, TransferError> {
    let view = ContainerHttpRequest {
        method: request.method,
        url: request.url.clone(),
        headers: request.headers.clone(),
        query: request.query.clone(),
        file: None,
    };
    let mut outbound = outbound_request(&view, deadline)?;
    if let Some(body) = &request.body {
        outbound.body = RequestBody::Json(body.clone());
    }
    Ok(outbound)
}

// one outbound container request through the pooled client, its body read up to the client's limit
pub async fn execute(
    client: &ProxiedClient,
    outbound: OutboundRequest,
) -> Result<ContainerHttpReply, TransferError> {
    let answer = client
        .send_following(outbound)
        .await?
        .buffered(client.limits.body_bytes)
        .await?;
    Ok(ContainerHttpReply {
        status: answer.status,
        headers: reply_headers(&answer.headers),
        body: answer.body,
    })
}
