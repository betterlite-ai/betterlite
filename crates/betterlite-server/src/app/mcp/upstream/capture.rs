use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_mcp::client::http_transport::capture::{
    BodyChunks, CapturedBody, ErrorCapture, Exchange,
};
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_redact::secret::Redactor;
use betterlite_server_mcp::mcp::debug::preview::upstream::exchange::exchange_response;
use betterlite_server_mcp::mcp::debug::preview::upstream::{BodyState, capture_error_response};
use futures_util::stream::unfold;
use futures_util::{Stream, TryStreamExt as _};

// capture_upstream_error_response, the response hook on LiteLLM's MCP clients: it reads and masks an error answer's first bytes
pub struct ServerErrorCapture {
    pub redactor: Arc<Redactor>,
}

impl ErrorCapture for ServerErrorCapture {
    fn capture<'body>(
        &'body self,
        exchange: Exchange,
        body: BodyChunks<'body>,
    ) -> Pin<Box<dyn Future<Output = CapturedBody> + Send + 'body>> {
        Box::pin(async move {
            // the boxed stream hides the unfold closure, whose BodyChunks argument would fail the Send proof of this future
            let mut chunks: Pin<
                Box<dyn Stream<Item = Result<Vec<u8>, McpHttpError>> + Send + 'body>,
            > = Box::pin(unfold(body, |mut rest| async move {
                rest.next_chunk().await.map(|chunk| (chunk, rest))
            }));
            let headers = &exchange.response_headers;
            let mut response = exchange_response(exchange.status, headers, Some(&exchange), None);
            if let Some(answer) = response.as_mut() {
                capture_error_response(answer, chunks.as_mut(), &self.redactor).await;
            }
            match response.map(|answer| (answer.body, answer.captured)) {
                Some((BodyState::Read(retained), captured)) => CapturedBody {
                    retained,
                    preview: captured.unwrap_or_default(),
                },
                // httpx's is_error covers only 4xx and 5xx, so the hook leaves any other answer whole for the client
                None | Some((BodyState::NotRead, _)) => CapturedBody {
                    retained: chunks.try_concat().await.unwrap_or_default(),
                    preview: String::new(),
                },
            }
        })
    }
}
