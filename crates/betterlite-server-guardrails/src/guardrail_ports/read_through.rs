mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_registry::rows::{
    GuardrailRow, GuardrailRows, row_to_guardrail,
};
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_server_base::registry_read_through::lookup::GuardrailLookup;
use betterlite_server_base::registry_read_through::resyncs::{
    DbObjects, GuardrailSync, ObjectType,
};
use betterlite_server_base::registry_read_through::{RegistryReadThrough, Resync, ResyncError};

const ACTIVE_STATUS: &str = "active";

pub struct RuntimeGuardrailSync<R: GuardrailRows> {
    pub runtime: Arc<GuardrailRuntime<R>>,
}

pub struct RuntimeGuardrailLookup<R: GuardrailRows> {
    pub runtime: Arc<GuardrailRuntime<R>>,
}

pub struct RuntimeGuardrailResync<R: GuardrailRows, D: DbObjects> {
    sync: RuntimeGuardrailSync<R>,
    db: D,
}

impl<R: GuardrailRows> RuntimeGuardrailSync<R> {
    async fn try_load_row(&self, row: &GuardrailRow) -> Result<bool, RegistryError> {
        let guardrail = match row_to_guardrail(row) {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(
                    guardrail_name = %row.guardrail_name,
                    %error,
                    "guardrail read-through could not decode the active row"
                );
                return Err(error);
            }
        };
        if let Err(error) = self.runtime.sync_locked(guardrail).await {
            tracing::warn!(
                guardrail_name = %row.guardrail_name,
                %error,
                "guardrail read-through could not synchronize the active row"
            );
            return Err(error);
        }
        let handler = self.runtime.handler().read().await;
        let initialized = self
            .runtime
            .registry()
            .get_initialized_guardrail_callback(&handler, &row.guardrail_name)
            .is_some();
        drop(handler);
        Ok(initialized)
    }
}

impl<R: GuardrailRows> GuardrailSync for RuntimeGuardrailSync<R> {
    async fn find_active(&self, name: &str) -> Result<Option<GuardrailRow>, ResyncError> {
        let found = self
            .runtime
            .registry()
            .find_guardrail_row_by_name(name)
            .await?;
        Ok(found.filter(|row| row.status == ACTIVE_STATUS))
    }

    async fn load_row(&self, row: GuardrailRow) -> bool {
        match self.try_load_row(&row).await {
            Ok(initialized) => initialized,
            Err(_error) => false,
        }
    }
}

impl<R: GuardrailRows, D: DbObjects> Resync for RuntimeGuardrailResync<R, D> {
    async fn resync(&self, key: &str) -> Result<bool, ResyncError> {
        if !self.db.enabled(ObjectType::Guardrails) {
            return Ok(false);
        }
        let Some(row) = self.sync.find_active(key).await? else {
            return Ok(false);
        };
        self.sync
            .try_load_row(&row)
            .await
            .map_err(ResyncError::from)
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
) -> RegistryReadThrough<RuntimeGuardrailResync<R, D>>
where
    R: GuardrailRows,
    D: DbObjects,
{
    RegistryReadThrough::new(RuntimeGuardrailResync {
        sync: RuntimeGuardrailSync { runtime },
        db: db_objects,
    })
}
