use async_stream::try_stream;
use async_trait::async_trait;
use betterlite_core::api::responses_create_http::service::{
    CreateRequest, CreateTransport, SentReply,
};
use betterlite_core::api::responses_stream_driver::source::{
    PayloadSource, SourceFailure, classify,
};
use betterlite_http::proxy::outbound::{OutboundRequest, text_headers};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_openai::stream::SseParser;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use super::Provider;

// The core streaming transport returns only payloads. Filter the response headers before handing off its body.
impl CreateTransport for Provider {
    async fn send(
        &self,
        request: CreateRequest,
        stream: bool,
    ) -> Result<SentReply, TransportError> {
        let client = &self.server.shared.client;
        if !stream {
            return CreateTransport::send(client, request, false).await;
        }
        let response = client
            .send_following(OutboundRequest {
                method: request.method,
                url: request.url,
                query: Vec::new(),
                headers: request.headers,
                body: request.body,
                deadline: request.timeout,
            })
            .await?;
        if !response.response.status().is_success() {
            return Ok(SentReply::Buffered(
                response.buffered(client.limits.body_bytes).await?,
            ));
        }
        let headers = text_headers(response.response.headers());
        let filtered = process_response_headers(HeaderSource::Upstream(&headers));
        let _previous = self.stream_headers.set(filtered);
        let mut body = response.body_stream().boxed();
        let items = try_stream! {
            let mut parser = SseParser::default();
            while let Some(chunk) = body.next().await {
                let bytes = chunk.map_err(|error| SourceFailure::Transport(classify(error)))?;
                let frames = parser.push(&bytes).map_err(|error| SourceFailure::Decode(error.to_string()))?;
                for payload in frames {
                    yield payload;
                }
            }
            for payload in parser.finish() {
                yield payload;
            }
        };
        Ok(SentReply::Streaming(Box::new(Source(items.boxed()))))
    }
}

pub(crate) struct Source(pub(crate) BoxStream<'static, Result<Vec<u8>, SourceFailure>>);

#[async_trait]
impl PayloadSource for Source {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        self.0.next().await
    }
}
