use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::spend_storage::MissingSessionId;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::payload::deps::PayloadClock;
use betterlite_logging::spend_bodies::SpendStoragePolicy;
use betterlite_redact::secret::Redactor;
use uuid::Uuid;

use crate::app::inference::response_cache::facade::slot_facade;
use crate::spend::callbacks::ports::{CallbackSpend, CallbackSpendWrite, EventPolicy};
use crate::spend::callbacks::write::RuntimeCallbackSpendWrite;
use crate::spend::payload::{SpendCache, SpendPayloadSettings};
use crate::spend::runtime::SpendRuntime;

pub(super) struct SpendWriter {
    pub runtime: Arc<SpendRuntime>,
    pub policy: Arc<dyn EventPolicy>,
    pub end_user: EndUserCostTrackingSettings,
    pub turn_off_message_logging: bool,
    pub missing_session_id: Option<MissingSessionId>,
    pub redactor: Arc<Redactor>,
    pub clock: Arc<dyn PayloadClock>,
    pub next_id: fn() -> Uuid,
}

#[async_trait]
impl CallbackSpendWrite for SpendWriter {
    async fn write(&self, spend: &CallbackSpend<'_>) -> bool {
        let (sanitize, active) = self.policy.snapshot().await;
        let settings = SpendPayloadSettings {
            storage: SpendStoragePolicy {
                sanitize,
                turn_off_message_logging: self.turn_off_message_logging,
            },
            missing_session_id: self.missing_session_id,
            end_user: self.end_user,
        };
        let cache = active.and_then(|configured| {
            slot_facade(&configured, Arc::clone(&self.redactor))
                .inspect_err(|error| tracing::warn!(%error, "spend logs cannot derive cache keys"))
                .ok()
                .map(|facade| -> Arc<dyn SpendCache + Send + Sync> { Arc::new(facade) })
        });
        RuntimeCallbackSpendWrite {
            runtime: Arc::clone(&self.runtime),
            settings,
            cache,
            clock: Arc::clone(&self.clock),
            session_uuid: (self.next_id)().to_string(),
        }
        .write(spend)
        .await
    }
}
