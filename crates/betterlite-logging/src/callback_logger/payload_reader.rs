use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::error::LoggerError;
use crate::spend_bodies::support::Fields;

// AdditionalLoggingUtils.get_request_response_payload: a logger that serves a whole logged request by its id
#[async_trait]
pub trait RequestPayloadReader: Send + Sync {
    async fn request_response_payload(
        &self,
        request_id: &str,
        start_time_utc: Option<DateTime<Utc>>,
        end_time_utc: Option<DateTime<Utc>>,
    ) -> Result<Option<Fields>, LoggerError>;
}
