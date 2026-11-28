use async_trait::async_trait;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::PassThroughResponse;
use betterlite_logging::passthrough_stream_logging::types::HandlerOutcome;

use super::error::ProviderLogError;
use super::input::ProviderLogInput;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderLogOutcome {
    pub result: Option<PassThroughResponse>,
    pub kwargs: PassThroughLoggingKwargs,
}
impl From<HandlerOutcome> for ProviderLogOutcome {
    fn from(outcome: HandlerOutcome) -> Self {
        Self {
            result: outcome.result,
            kwargs: outcome.kwargs,
        }
    }
}
#[async_trait]
pub trait ProviderLogHandler: Send + Sync {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError>;
}
