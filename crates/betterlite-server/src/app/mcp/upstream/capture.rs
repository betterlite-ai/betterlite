mod tests;

use std::sync::Arc;

use betterlite_http::user_url::httpx_url::HttpxUrl;
use betterlite_mcp::client::http_transport::capture::{
    BodyChunks, CapturedBody, ErrorCapture, Exchange,
};
use betterlite_redact::secret::Redactor;
use betterlite_server_mcp::mcp::debug::preview::upstream::{
    BodyState, UpstreamRequest, UpstreamResponse, capture_error_response,
};
use futures_util::future::BoxFuture;
use futures_util::stream::{self, Stream};
use http::StatusCode;

pub(super) struct ServerErrorCapture {
    pub(super) redactor: Arc<Redactor>,
}

impl ErrorCapture for ServerErrorCapture {
    fn capture<'body>(
        &'body self,
        exchange: Exchange,
        body: BodyChunks<'body>,
    ) -> BoxFuture<'body, CapturedBody> {
        let chunks = stream::unfold(body, |mut remaining| async move {
            let chunk = remaining.next_chunk().await?;
            Some((chunk, remaining))
        });
        Box::pin(self.read(exchange, chunks))
    }
}

impl ServerErrorCapture {
    async fn read<Chunks, Error>(&self, exchange: Exchange, chunks: Chunks) -> CapturedBody
    where
        Chunks: Stream<Item = Result<Vec<u8>, Error>>,
    {
        let mut response = UpstreamResponse {
            status: StatusCode::from_u16(exchange.status).unwrap_or_default(),
            request: request(&exchange),
            headers: exchange.response_headers,
            body: BodyState::NotRead,
            captured: None,
        };
        capture_error_response(&mut response, chunks, &self.redactor).await;
        CapturedBody {
            retained: match response.body {
                BodyState::Read(bytes) => bytes,
                BodyState::NotRead => Vec::new(),
            },
            preview: response.captured.unwrap_or_default(),
        }
    }
}

// Without the URL the preview cannot safely mask credentials echoed from the query string.
pub(super) fn request(exchange: &Exchange) -> Option<UpstreamRequest> {
    let url = HttpxUrl::parse(exchange.url.as_str()).ok()?;
    Some(UpstreamRequest {
        method: exchange.method.to_string(),
        url,
        headers: exchange.request_headers.clone(),
        body: BodyState::Read(exchange.request_body.to_vec()),
    })
}
