use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::logger::DatadogLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::payload_reader::RequestPayloadReader;
use crate::spend_bodies::support::Fields;

#[must_use]
pub const fn get_request_response_payload(
    _logger: &DatadogLogger,
    _request_id: &str,
    _start_time_utc: Option<DateTime<Utc>>,
    _end_time_utc: Option<DateTime<Utc>>,
) -> Option<Fields> {
    // LiteLLM's AdditionalLoggingUtils dispatch reads None as this logger keeping no request or response payloads
    None
}

#[async_trait]
impl RequestPayloadReader for DatadogLogger {
    async fn request_response_payload(
        &self,
        request_id: &str,
        start_time_utc: Option<DateTime<Utc>>,
        end_time_utc: Option<DateTime<Utc>>,
    ) -> Result<Option<Fields>, LoggerError> {
        Ok(get_request_response_payload(
            self,
            request_id,
            start_time_utc,
            end_time_utc,
        ))
    }
}
