pub mod chunk;
pub mod error;
pub mod options;
pub mod reply;

use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::utf8_text::decode_replacing_invalid;
use uuid::Uuid;

use crate::codestral_records::error::TextCompletionCodestralError;

mod tests;

pub const MAX_RECORD_BYTES: usize = TransportLimits::DEFAULT.body_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordSource {
    pub id: Uuid,
    pub created: i64,
}

// httpx hands LiteLLM a lossy decode of the bytes, so bad UTF-8 never fails here
pub fn record_text(body: &[u8]) -> Result<String, TextCompletionCodestralError> {
    if body.len() > MAX_RECORD_BYTES {
        return Err(TextCompletionCodestralError::TooLarge {
            size: body.len(),
            limit: MAX_RECORD_BYTES,
        });
    }
    Ok(decode_replacing_invalid(body))
}
