use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_db::ptu::rollup::alert::OperatorAlert;
use futures_util::future::BoxFuture;

use crate::failure_hook::alerts::AlertError;
use crate::spend::capture_rate::CaptureRateAlert;
use crate::state::auth_key_lookup::failure_hook::DbFailureAlerts;

mod tests;

// LiteLLM's alerting_handler answers without sending when alerting is unset, which an empty slot stands for
impl OperatorAlert for DbFailureAlerts {
    type Error = AlertError;

    fn send<'message>(
        &'message self,
        message: &'message str,
    ) -> BoxFuture<'message, Result<(), AlertError>> {
        // update_values refills the slot, so each alert takes the ProxyAlerts it holds now and lets the lock go before the send
        let held = self
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Box::pin(async move {
            let Some(alerts) = held else {
                return Ok(());
            };
            OperatorAlert::send(alerts.as_ref(), message).await
        })
    }
}

// the capture rate check's alert is the same High failed_tracking_spend call the PTU rollup makes
#[async_trait]
impl CaptureRateAlert for DbFailureAlerts {
    type Error = AlertError;

    async fn alert(&self, message: &str) -> Result<(), AlertError> {
        OperatorAlert::send(self, message).await
    }
}
