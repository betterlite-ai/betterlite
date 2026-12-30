pub mod chunk;
pub mod event;

use std::error::Error as StdError;
use std::iter::successors;
use std::mem;
use std::num::NonZeroUsize;

use betterlite_http::error::HttpError;
use thiserror::Error;
use tokio::time::error::Elapsed;

const MAX_BUFFER_BYTES: usize = 0x0010_0000;
// 4 KiB over the provider cap, for a gateway that normalizes an event at the cap before a route parses it again
const RELAYED_BUFFER_BYTES: usize = 0x0010_1000;

#[derive(Debug, Error)]
pub enum SseError {
    #[error("the provider SSE event exceeds the byte limit")]
    TooLarge,
    #[error("{0}")]
    Body(#[source] HttpError),
    #[error("{0}")]
    Timeout(#[source] Elapsed),
}

impl SseError {
    pub(crate) fn is_disconnect(&self) -> bool {
        let Self::Body(HttpError::Request(source)) = self else {
            return false;
        };
        // A decoder can fail even when the HTTP connection delivered the whole body.
        let mut causes = successors(source.source(), |&cause| cause.source());
        !source.is_timeout() && causes.any(<dyn StdError>::is::<hyper::Error>)
    }
}

#[derive(Debug)]
pub struct SseParser {
    buffer: Vec<u8>,
    limit: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self {
            buffer: Vec::new(),
            limit: RELAYED_BUFFER_BYTES,
        }
    }
}

impl SseParser {
    #[must_use]
    pub const fn provider() -> Self {
        Self {
            buffer: Vec::new(),
            limit: MAX_BUFFER_BYTES,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, SseError> {
        if self.buffer.len().saturating_add(bytes.len()) > self.limit {
            return Err(SseError::TooLarge);
        }
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = event_end(&self.buffer) {
            let event = self.buffer.drain(..end.get()).collect::<Vec<_>>();
            let payload = event_payload(&event);
            if !payload.is_empty() {
                events.push(payload);
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Vec<Vec<u8>> {
        let remainder = mem::take(&mut self.buffer);
        let payload = event_payload(&remainder);
        if payload.is_empty() {
            Vec::new()
        } else {
            vec![payload]
        }
    }
}

fn event_end(buffer: &[u8]) -> Option<NonZeroUsize> {
    let mut line_start = 0;
    let mut skip_lf = false;
    for (position, byte) in buffer.iter().enumerate() {
        if skip_lf && *byte == b'\n' {
            line_start = position.checked_add(1)?;
            skip_lf = false;
            continue;
        }
        skip_lf = *byte == b'\r';
        if !matches!(*byte, b'\r' | b'\n') {
            continue;
        }
        let end = position.checked_add(1)?;
        if position == line_start {
            let length = if skip_lf && buffer.get(end) == Some(&b'\n') {
                end.checked_add(1)?
            } else {
                end
            };
            return NonZeroUsize::new(length);
        }
        line_start = end;
    }
    None
}

fn event_payload(event: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    for line in event.split(|byte| *byte == b'\n' || *byte == b'\r') {
        let Some(data_line) = line.strip_prefix(b"data:") else {
            continue;
        };
        let line_payload = data_line.strip_prefix(b" ").unwrap_or(data_line);
        if !payload.is_empty() {
            payload.push(b'\n');
        }
        payload.extend_from_slice(line_payload);
    }
    payload
}

mod tests;
