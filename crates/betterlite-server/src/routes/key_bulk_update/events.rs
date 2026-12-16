use async_trait::async_trait;
use betterlite_db::key_user_writes::retry::{FailureEvent, FailureFuture, FailureSink};
use betterlite_server_management::{
    key_events::types::{KeyEventCaller, UpdatedEvent},
    key_update_write::effects::UpdatedDelivery,
};
use std::sync::Arc;

pub(super) struct Diagnostics;
#[cfg_attr(test, mutants::skip)]
impl FailureSink for Diagnostics {
    fn record(&self, _event: FailureEvent<'_>) -> FailureFuture<'_> {
        Box::pin(async {
            tracing::warn!("bulk key database write failed");
        })
    }
}
#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl UpdatedDelivery for Diagnostics {
    async fn deliver(
        self: Arc<Self>,
        _event: UpdatedEvent,
        _caller: KeyEventCaller,
        _changed_by: Option<String>,
    ) {
        tracing::debug!("key updated; no key event sink configured");
    }
}
