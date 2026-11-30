use betterlite_logging::logging_success::ports::SuccessClock;
use chrono::{DateTime, FixedOffset, TimeDelta};

use crate::resolved_key::auth::ParentOtelSpan;

// The AUTH success hook LiteLLM schedules before the key object is validated.
#[derive(Clone, Debug)]
pub struct AuthServiceEvent {
    pub route: String,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub duration: TimeDelta,
    pub parent_otel_span: Option<ParentOtelSpan>,
}

impl AuthServiceEvent {
    #[must_use]
    pub fn until_now(
        route: &str,
        start_time: DateTime<FixedOffset>,
        parent_otel_span: Option<ParentOtelSpan>,
        clock: &dyn SuccessClock,
    ) -> Self {
        let end_time = clock.now();
        Self {
            route: route.to_owned(),
            start_time,
            end_time,
            duration: end_time.signed_duration_since(start_time),
            parent_otel_span,
        }
    }
}

// user_api_key_service_logger_obj.async_service_success_hook, behind a port so B012's sink and delivery stay outside this crate.
pub trait AuthServiceSink: Send + Sync {
    fn emit(&self, event: &AuthServiceEvent);
}
