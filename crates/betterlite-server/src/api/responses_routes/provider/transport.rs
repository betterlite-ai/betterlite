use crate::api::responses_routes::chat::ChatChunks;
use async_stream::try_stream;
use async_trait::async_trait;
use betterlite_core::api::api_boundaries::{ApiBoundariesInput, ApiLimits, JsonBoundary};
use betterlite_core::api::response_synthetic_events::constants::TOOL_ARGUMENTS_DELTA_EVENTS;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create_http::service::{
    CreateRequest, CreateTransport, SentReply,
};
use betterlite_core::api::responses_stream_driver::source::{
    PayloadSource, SourceFailure, classify,
};
use betterlite_core::api::responses_stream_events::{JsonShape, decode_responses_stream_value};
use betterlite_http::proxy::outbound::{OutboundRequest, text_headers};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::call_helpers::headers::{
    AdditionalHeaders, ProviderHeaderProjection, set_provider_response_headers,
};
use betterlite_models::decisions::Json;
use betterlite_openai::stream::SseParser;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use futures_util::StreamExt as _;
use tokio::sync::OnceCell;

use super::Provider;

mod tests;

#[derive(Default)]
pub(in crate::api::responses_routes) struct StreamHeaders {
    pub(super) captured: OnceCell<ProviderHeaderProjection>,
}

impl StreamHeaders {
    pub(in crate::api::responses_routes) fn get(&self) -> Option<&AdditionalHeaders> {
        self.captured
            .get()
            .map(|projection| &projection.additional_headers)
    }
}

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
        let projection = set_provider_response_headers(&AdditionalHeaders::new(), &headers);
        let _previous = self.stream_headers.captured.set(projection);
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

// Both routes consume the same live source before their iterators retain text and tool arguments.
pub(super) fn bounded(answer: Created<()>) -> Created<()> {
    let Created::Live(mut live) = answer else {
        return answer;
    };
    live.source = Box::new(BoundedSource {
        source: live.source,
        retained: 0,
        limits: ApiLimits::default(),
    });
    Created::Live(live)
}

struct BoundedSource {
    source: Box<dyn PayloadSource>,
    retained: usize,
    limits: ApiLimits,
}

#[async_trait]
impl PayloadSource for BoundedSource {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        let item = self.source.next_payload().await?;
        Some(item.and_then(|payload| {
            let known_bytes = self
                .retained
                .saturating_add(delta_bytes(&payload, &self.limits));
            let input = ApiBoundariesInput::Json(JsonBoundary { known_bytes });
            self.limits
                .check(input)
                .map_err(|error| SourceFailure::Decode(error.to_string()))?;
            self.retained = known_bytes;
            Ok(payload)
        }))
    }
}

fn delta_bytes(payload: &[u8], limits: &ApiLimits) -> usize {
    let Ok(Json::Object(fields)) = decode_responses_stream_value(payload, limits) else {
        return 0;
    };
    let Some(Json::Text(kind)) = fields.get("type") else {
        return 0;
    };
    if kind != "response.output_text.delta" && !TOOL_ARGUMENTS_DELTA_EVENTS.contains(&kind.as_str())
    {
        return 0;
    }
    fields
        .get("delta")
        .and_then(JsonShape::optional_str)
        .map_or(0, str::len)
}
