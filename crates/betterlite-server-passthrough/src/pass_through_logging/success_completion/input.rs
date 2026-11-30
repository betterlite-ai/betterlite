use std::sync::Arc;

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};

use crate::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;

use super::exchange::UpstreamExchange;
use super::state::PassThroughRequestState;

// pass_through_async_success_handler's arguments, with the logging object owned so the relay can keep it.
pub struct CompletionInput<'input> {
    pub logging_obj: Arc<StreamLoggingObject>,
    pub call_log: &'input mut LoggingState,
    pub upstream: &'input UpstreamExchange,
    pub response_body: Option<PassThroughResponseBody>,
    pub url_route: &'input str,
    pub result: &'input str,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub cache_hit: bool,
    pub request_body: JsonMap,
    pub custom_llm_provider: Option<&'input str>,
    pub state: &'input mut PassThroughRequestState,
    pub kwargs: PassThroughLoggingKwargs,
}
