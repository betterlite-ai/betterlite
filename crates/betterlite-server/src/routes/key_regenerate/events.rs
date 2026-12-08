use std::sync::Arc;

use async_trait::async_trait;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_events::types::{KeyEventCaller, RotatedEvent};
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_rotation::ports::RotatedHook;
use betterlite_server_management::key_rotation_write::effects::RotatedDelivery;

// No event sink is composed for rotated keys at this commit; the queued delivery and the awaited hook both log here.
pub(super) struct RotatedSink;

#[async_trait]
impl RotatedDelivery for RotatedSink {
    #[cfg_attr(test, mutants::skip)]
    async fn deliver(
        self: Arc<Self>,
        _event: RotatedEvent,
        _caller: KeyEventCaller,
        _changed_by: Option<String>,
    ) {
        tracing::debug!("no key event sink is configured for a rotated key");
    }
}

#[async_trait]
impl RotatedHook for RotatedSink {
    #[cfg_attr(test, mutants::skip)]
    async fn rotated(
        &self,
        _event: RotatedEvent,
        _caller: &CreateCaller,
        _changed_by: &str,
    ) -> Result<(), CaughtFailure> {
        tracing::debug!("no key event sink is configured for a rotated key");
        Ok(())
    }
}
