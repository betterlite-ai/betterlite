use std::time::Duration;

use betterlite_http::error::HttpError;
use betterlite_server_base::keepalive_interval::{PingSetting, coerce_keepalive_interval};
use betterlite_server_base::stream_chunks::SSE_FRAME_DELIMITERS;
use betterlite_server_management::shared_stream::tail::{
    SSE_COMMENT_PING, SSE_STREAM_START_TAIL, advance_sse_tail,
};
use futures_util::stream::{Stream, StreamExt as _};
use http::header::{CONTENT_TYPE, HeaderMap};
use tokio::time::timeout;

use super::ports::{SseByteStream, SseKeepalive};

mod tests;

const SSE_MEDIA_TYPE: &str = "text/event-stream";

// wrap_passthrough_sse_bytes_with_keepalive_pings: a comment inside a binary transport would corrupt it
pub struct CommentPingKeepalive;

impl SseKeepalive for CommentPingKeepalive {
    fn wrap(
        &self,
        stream: SseByteStream,
        ping_interval_seconds: Option<f64>,
        upstream_headers: &HeaderMap,
    ) -> SseByteStream {
        let setting = ping_interval_seconds.map(PingSetting::Seconds);
        let Some(interval) = coerce_keepalive_interval(setting.as_ref()) else {
            return stream;
        };
        let declared_sse = upstream_headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|media| media.trim().eq_ignore_ascii_case(SSE_MEDIA_TYPE));
        if !declared_sse {
            return stream;
        }
        paced(stream, interval).boxed()
    }
}

// StreamExt::next is cancel safe, so a ping leaves the upstream read where it was
fn paced(
    stream: SseByteStream,
    interval: Duration,
) -> impl Stream<Item = Result<Vec<u8>, HttpError>> + Send + 'static {
    async_stream::stream! {
        let mut inner = stream;
        // the relayed chunks are raw reads, so a stall halfway through a frame must not get a comment spliced in
        let mut recent_tail = SSE_STREAM_START_TAIL.to_vec();
        loop {
            match timeout(interval, inner.next()).await {
                Err(_elapsed) => {
                    let at_boundary = SSE_FRAME_DELIMITERS
                        .iter()
                        .any(|delimiter| recent_tail.ends_with(delimiter.as_bytes()));
                    if at_boundary {
                        yield Ok(SSE_COMMENT_PING.as_bytes().to_vec());
                    }
                }
                Ok(None) => return,
                Ok(Some(Ok(chunk))) => {
                    recent_tail = advance_sse_tail(&recent_tail, &chunk);
                    yield Ok(chunk);
                }
                Ok(Some(Err(error))) => {
                    yield Err(error);
                    return;
                }
            }
        }
    }
}
