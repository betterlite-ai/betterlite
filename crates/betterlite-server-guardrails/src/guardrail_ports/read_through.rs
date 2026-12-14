mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;
use betterlite_guardrails::guardrail_registry::rows::{
    GuardrailRow, GuardrailRows, row_to_guardrail,
};
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_server_base::registry_read_through::lookup::GuardrailLookup;
use betterlite_server_base::registry_read_through::resyncs::{
    DbObjects, GuardrailResync, GuardrailSync,
};
use betterlite_server_base::registry_read_through::{RegistryReadThrough, ResyncError};

const ACTIVE_STATUS: &str = "active";

pub struct RuntimeGuardrailSync<R: GuardrailRows> {
    pub runtime: Arc<GuardrailRuntime<R>>,
}

pub struct RuntimeGuardrailLookup<R: GuardrailRows> {
    pub runtime: Arc<GuardrailRuntime<R>>,
}

impl<R: GuardrailRows> GuardrailSync for RuntimeGuardrailSync<R> {
    async fn find_active(&self, name: &str) -> Result<Option<GuardrailRow>, ResyncError> {
        let found = self
            .runtime
            .registry()
            .find_guardrail_row_by_name(name)
            .await
            .map_err(|source| ResyncError::Failed {
                message: source.to_string(),
            })?;
        Ok(found.filter(|row| row.status == ACTIVE_STATUS))
    }

    async fn load_row(&self, row: GuardrailRow) -> bool {
        let guardrail = match row_to_guardrail(&row) {
            Ok(guardrail) => guardrail,
            Err(error) => {
                tracing::warn!(
                    guardrail_name = %row.guardrail_name,
                    %error,
                    "guardrail read-through could not decode the active row"
                );
                return false;
            }
        };
        if let Err(error) = self.runtime.sync_locked(guardrail).await {
            tracing::warn!(
                guardrail_name = %row.guardrail_name,
                %error,
                "guardrail read-through could not synchronize the active row"
            );
            return false;
        }
        let handler = self.runtime.handler().read().await;
        let initialized = self
            .runtime
            .registry()
            .get_initialized_guardrail_callback(&handler, &row.guardrail_name)
            .is_some();
        drop(handler);
        initialized
    }
}

#[async_trait]
impl<R: GuardrailRows> GuardrailLookup for RuntimeGuardrailLookup<R> {
    async fn initialized(&self, guardrail_name: &str) -> Option<Arc<GuardrailCallback>> {
        let handler = self.runtime.handler().read().await;
        let callback = self
            .runtime
            .registry()
            .get_initialized_guardrail_callback(&handler, guardrail_name);
        drop(handler);
        callback
    }
}

#[must_use]
pub fn guardrail_read_through<R, D>(
    runtime: Arc<GuardrailRuntime<R>>,
    db_objects: D,
) -> RegistryReadThrough<GuardrailResync<RuntimeGuardrailSync<R>, D>>
where
    R: GuardrailRows,
    D: DbObjects,
{
    RegistryReadThrough::new(GuardrailResync {
        sync: RuntimeGuardrailSync { runtime },
        db: db_objects,
    })
}
