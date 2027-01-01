use crate::api::responses_routes::chat::ChatChunks;
use async_stream::try_stream;
use betterlite_core::api::responses_create_http::service::{
    CreateRequest, CreateTransport, SentReply,
};
use betterlite_core::api::responses_stream_driver::source::{SourceFailure, classify};
use betterlite_http::proxy::outbound::{OutboundRequest, text_headers};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_openai::stream::SseParser;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use futures_util::StreamExt as _;

use super::Provider;

// The core streaming transport returns only payloads. Filter the response headers before handing off its body.
impl CreateTransport for Provider {
    #[expect(
        clippy::disallowed_methods,
        reason = "try_stream!'s ? desugaring always calls Into::into to build the yielded Err; ordinary ? elsewhere still uses From::from and stays checked"
    )]
    async fn send(
        &self,
        request: CreateRequest,
        stream: bool,
    ) -> Result<SentReply, TransportError> {
        let client = &self.server.shared.client;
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
        if !stream || !response.response.status().is_success() {
            let reply = response.buffered(client.limits.body_bytes).await?;
            return Ok(SentReply::Buffered(reply));
        }
        let ResponseHeaders(headers) = text_headers(response.response.headers());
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
        Ok(SentReply::Streaming(Box::new(ChatChunks(items.boxed()))))
    }
}
