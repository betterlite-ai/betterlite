use super::messages_attempt::{MessagesAttemptAdapter, MessagesConfig};
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_generic::ports::{MessagesAttempt, MessagesEntry, MessagesEntryCall};
use std::sync::Arc;
pub struct MessagesEntryAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<MessagesConfig>,
}
#[async_trait]
impl MessagesEntry for MessagesEntryAdapter {
    async fn with_streaming_fallbacks(
        &self,
        call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        let _router = self.source.current()?;
        let attempt: Arc<dyn MessagesAttempt> = Arc::new(MessagesAttemptAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
        });
        call.router
            .generic_call_with_fallbacks(call.call_type, call.executor, Some(attempt), call.request)
            .await
    }
}
