use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::logger::DatadogLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::payload_reader::RequestPayloadReader;
use crate::spend_bodies::support::Fields;

#[async_trait]
impl RequestPayloadReader for DatadogLogger {
    async fn request_response_payload(
        &self,
        _request_id: &str,
        _start_time_utc: Option<DateTime<Utc>>,
        _end_time_utc: Option<DateTime<Utc>>,
    ) -> Result<Option<Fields>, LoggerError> {
        // LiteLLM's AdditionalLoggingUtils dispatch reads None as this logger keeping no request or response payloads
        Ok(None)
    }
}
