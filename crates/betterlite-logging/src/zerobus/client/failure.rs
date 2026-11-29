use betterlite_models::utf8_text::decode_replacing_invalid;

use crate::zerobus::client::types::{RETRYABLE_INGEST_STATUS_CODES, ZerobusIngestFailure};

pub(crate) fn status_failure(what: &str, status: u16, body: &[u8]) -> ZerobusIngestFailure {
    ZerobusIngestFailure {
        detail: format!(
            "{what} returned {status}: {}",
            decode_replacing_invalid(body)
        )
        .chars()
        .take(500)
        .collect(),
        retryable: RETRYABLE_INGEST_STATUS_CODES.contains(&status),
    }
}
